//! Oracle 驱动：纯 Rust 的 Oracle TNS（oracle-rs），装完即用，不要 OCI / ODPI-C。
//!
//! 方言口径：
//! - 标识符 `"NAME"`，内部 `"` 双写。字典视图回的名字本来就是大写（未加引号建的
//!   对象在服务端已折叠成大写），照原样加引号不改变含义，同时兼容真建出来的
//!   小写对象
//! - 没有「库 → 模式 → 表」三层：Oracle 的模式就是用户，表名两段 `模式.表`。
//!   连接表单的「初始数据库」栏存服务名（或 SID），只参与登录，不进表名
//! - 分页用 12c+ 的 `OFFSET n ROWS FETCH NEXT m ROWS ONLY`
//! - 会话字符集按 UTF8 送（驱动默认），所以文本常量用普通 `'...'`，不需要 `N'..'`
//! - 认证只有用户名 + 口令：oracle-rs 只实现了 11g/12c 的口令校验器，SYSDBA /
//!   SYSOPER 角色、外部认证、代理认证、TNS 描述符、DRCP、SCAN 重定向都没有，
//!   所以连接界面上不摆这些控件（摆了就是点了没反应的死入口）
//! - DML 之后自动提交：驱动那边默认不提交，不补这一下，用户点完「应用」看到
//!   「1 行已写入」而库里其实没变，等于丢数据
//! - CLOB / BLOB 网格单元只预览前若干行、每格截前若干字符（定位符要单独往返）；
//!   正文全量另有 `read_lob` / `read_lob_bytes` 两条按需通道，导出与单元格编辑走它们
//! - 会话级 NLS 在登录后立刻固定（见 `nls_sql`）：DATE / TIMESTAMP / 小数的文本
//!   形态由驱动自己定的格式模型说话，不听服务端的默认值
//! - 每条语句都带时间预算（见 `on_conn`）：超时就中止任务、拔线重连，
//!   不会让一条跑死的 SELECT 冻住整条共享会话
//!
//! 驱动对上层是同步接口：内部统一在这个模块的运行时上跑 async 调用。调用点不能
//! 位于 tokio 运行时线程里（MCP 后台已用 spawn_blocking 隔开）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use oracle_rs::types::{OracleDate, OracleTimestamp};
use oracle_rs::{ColumnInfo, Config, Connection, ConnectionState, Error, LobData, LobValue, OracleType, QueryResult, Row, Statement, Value};

use crate::backend::TxHandle;
use crate::db_types::{ColMeta, ExecOutcome, GridChanges, ScriptRun, SelectPage, StmtRun};

/// 查询页一次取回的最大行数。
pub const QUERY_ROW_LIMIT: usize = 5000;
/// 一格 CLOB 预览的字符数：再多网格也显示不完，白白拖慢取数。
const LOB_PREVIEW_CHARS: u64 = 2000;
/// 一页里最多给多少行读 LOB 正文：定位符要单独往返，几千行全读会把打开
/// 表页变成几千次网络请求。
const LOB_PREVIEW_ROWS: usize = 200;
/// `read_lob` / `read_lob_bytes` 一次最多取回的量（字符 / 字节）：不设上限的话
/// 一个 2 GB 的 BLOB 会把整份正文吸进内存，界面直接卡死。传 `limit` 可以更小。
pub const LOB_FETCH_LIMIT: u64 = 32 * 1024 * 1024;
/// 分块读 LOB 的块大小（字符 / 字节）：一次读完要走超大包，服务端与驱动都容易
/// 在这条路上翻车；按块取既稳又能中途受时间预算约束。
const LOB_CHUNK: u64 = 256 * 1024;
/// SQL 字面量的字节上限：Oracle 的字符字面量最长 4000 字节，超了要拆段拼接。
const LITERAL_MAX_BYTES: usize = 2000;
const NULL_TEXT: &str = "NULL";
/// 行身份用 ROWID 时补进 SELECT 清单的隐藏列名（取完数就摘掉，不进网格）。
pub const ROWID_COL: &str = "DARO$ROWID";
/// 列形未知（`SELECT *`）又要挂 ROWID 时的表别名：`SELECT *, ROWID` 不合法。
const TABLE_ALIAS: &str = "DARO$T";
/// 登录（TCP 连接 + TNS 握手 + 认证）的时间预算。`DARO_ORACLE_CONNECT_SECS` 覆盖。
pub static CONNECT_BUDGET: LazyLock<Duration> =
    LazyLock::new(|| env_secs("DARO_ORACLE_CONNECT_SECS", 15));
/// 单条语句（含首包与后续 `fetch_more`、LOB 分块读）的时间预算。
/// `DARO_ORACLE_STMT_SECS` 覆盖。
pub static STMT_BUDGET: LazyLock<Duration> = LazyLock::new(|| env_secs("DARO_ORACLE_STMT_SECS", 120));

/// 读环境变量里的秒数：非法值 / 没设都回落到默认，0 一律按默认处理
/// （0 秒预算等于每条语句一发出就判超时，那是配置写错而不是意图）。
fn env_secs(key: &str, default: u64) -> Duration {
    let n = std::env::var(key).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default);
    Duration::from_secs(if n == 0 { default } else { n })
}

/// 会话已经废掉的 ORA 编号：服务端自己说「你没登录了 / 会话被踢 / 连接断了 /
/// 超时回收」。这些一律按断线处理（摘句柄、下条重连），不能当普通语句错误
/// 丢给用户——否则每个句柄都要先吃一次假错才恢复。
/// - 28   会话被 DBA 杀掉（ORA-00028: your session has been killed）
/// - 1012 还没登录（连接被服务端回收后重发语句）
/// - 3113 / 3114 通道的另一端没了 / 这端不是 Oracle 会话
/// - 3135 连接失去（idle timeout / RESOURCE_MANAGER 回收）
pub fn dead_session_code(code: u32) -> bool {
    matches!(code, 28 | 1012 | 3113 | 3114 | 3135)
}

/// 从驱动错误里取 ORA 编号（两种报错形态的编号都是正数）。
fn ora_number(e: &Error) -> Option<u32> {
    match e {
        Error::OracleError { code, .. } | Error::ServerError { code, .. } if *code > 0 => Some(*code),
        _ => None,
    }
}

/// 系统模式不列进树（与「模式就是用户」配套）。
const SYSTEM_SCHEMAS: &[&str] = &[
    "APPQOSSYS", "AUDSYS", "CTXSYS", "DBSFWUSER", "DIP", "DMSYS", "EXFSYS", "GGSYS", "GSMADMIN_INTERNAL",
    "LBACSYS", "MDSYS", "OLAPSYS", "ORDDATA", "ORDPLUGINS", "ORDSYS", "OUTLN", "SI_INFORMTN_SCHEMA",
    "SYS", "SYSMAN", "SYSTEM", "TSMSYS", "WMSYS", "XDB", "ANONYMOUS", "MDDATA", "OJVMSYS", "DVSYS",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// 「初始数据库」栏填的值：服务名或 SID，看 `sid`
    pub service: String,
    /// true = 按 SID 连（`Config::with_sid`），false = 按服务名（Navicat 默认）
    pub sid: bool,
}

/// 驱动内部错误：除了给用户看的文案，还标出「这条连接是否已经废了」。
///
/// 坏连接必须从注册表里摘掉，下次 `ensure` 才会重连；靠文案猜会把
/// `ORA-00942: 表或视图不存在` 这类服务端报错误判成断线，白白重连一次。
#[derive(Debug)]
pub struct Fail {
    pub msg: String,
    pub broken: bool,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl Fail {
    pub fn msg(m: impl Into<String>) -> Self {
        Fail { msg: m.into(), broken: false }
    }
}

impl From<String> for Fail {
    fn from(msg: String) -> Self {
        Fail { msg, broken: false }
    }
}

impl From<&str> for Fail {
    fn from(msg: &str) -> Self {
        Fail { msg: msg.to_string(), broken: false }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        // oracle-rs 的 is_connection_error 没算 ConnectionNotReady：会话已经废了
        // 却不被归成连接类错误，不摘句柄的话之后每条语句都卡在 "connection not ready"。
        // 同理，服务端自己回「会话已断」的那几个 ORA 编号（见 `dead_session_code`）
        // 在驱动眼里只是普通 OracleError，不摘句柄用户就得每个句柄先吃一次假错。
        Fail {
            broken: e.is_connection_error()
                || matches!(e, Error::ConnectionNotReady)
                || ora_number(&e).is_some_and(|c| dead_session_code(c)),
            msg: db_err(&e),
        }
    }
}

type R<T> = Result<T, Fail>;

/// 把驱动的报错翻成用户能行动的一句话：协议分帧、消息名那些包装层去掉，
/// 但 `ORA-xxxxx` 编号留着（用户会拿编号去查官方文档）。
fn db_err(e: &Error) -> String {
    match e {
        Error::OracleError { code, message } => format!("ORA-{code:05}: {}", message.trim()),
        Error::ServerError { code, message } if *code > 0 => format!("ORA-{code:05}: {}", message.trim()),
        Error::InvalidServiceName { .. } | Error::InvalidSid { .. } => {
            format!("Oracle 监听器上没有这个服务名 / SID：{}", e)
        }
        Error::InvalidCredentials => "Oracle 登录被拒：用户名或口令不对".to_string(),
        Error::AuthenticationFailed(m) => format!("Oracle 登录被拒：{m}"),
        Error::UnsupportedVerifierType(t) => format!(
            "服务端用了 daro 不支持的口令校验器（类型 {t:#x}）；需要 11g 或 12c 校验器"
        ),
        Error::NativeNetworkEncryptionRequired => {
            "服务端要求原生网络加密（SQLNET.ENCRYPTION_REQUIRED），oracle-rs 不支持".to_string()
        }
        Error::ConnectionRedirect(addr) | Error::ConnectionRedirected { address: addr } => format!(
            "服务端把连接重定向到 {addr}（RAC SCAN）；daro 不跟随重定向，请直连数据库节点的主机名"
        ),
        Error::FeatureNotSupported(m) => format!("daro 的 Oracle 驱动不支持：{m}"),
        Error::ConnectionNotReady => {
            "Oracle 会话已不可用（上一条语句把它打断了），下一条语句会自动重连".to_string()
        }
        // oracle-rs 0.1.7 走「重置协议」时，服务端回完就关连接，ORA 文本拿不到。
        // 这里不猜编号，只把排查方向和「会话已断开、下条会重连」交代清楚。
        Error::ConnectionClosedByServer(m)
            if m.contains("without providing error details") =>
        {
            "Oracle 在执行这条语句时报错，并直接重置了会话；驱动版本拿不到 ORA 编号。\
             常见原因是表 / 视图不存在或当前用户没权限、列名大小写与字典不符、SQL 语法有误、\
             违反唯一 / 外键约束。连接已断开，下一条语句会重新登录。"
                .to_string()
        }
        Error::ConnectionClosedByServer(m) if !m.trim().is_empty() => {
            format!("Oracle 服务端关闭了连接：{}", m.trim())
        }
        Error::ConnectionClosedByServer(_) => "Oracle 服务端关闭了连接".to_string(),
        other => other.to_string(),
    }
}

/// 报错文案里挑出 ORA 编号，用来把常见目录报错补成中文说明。
pub fn ora_code(msg: &str) -> Option<u32> {
    let rest = msg.strip_prefix("ORA-")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// 对象解析类报错补一句人话：ORA-00942 也可能是没权限，不能断言表不存在。
pub fn explain(msg: &str) -> String {
    match ora_code(msg) {
        Some(942) => format!("{msg}（表 / 视图不存在，或当前用户没有它的权限）"),
        Some(904) => format!("{msg}（列名不存在；大小写要和字典里的一致）"),
        Some(1031) => format!("{msg}（权限不足）"),
        Some(12899) => format!("{msg}（值超出列的宽度）"),
        Some(1) => format!("{msg}（违反唯一约束）"),
        Some(2291) | Some(2292) => format!("{msg}（外键约束冲突）"),
        Some(28) => format!("{msg}（会话已被 DBA 终止；本条未执行，重试会自动重连）"),
        Some(1012) => format!("{msg}（会话已被服务端回收；本条未执行，重试会自动重连）"),
        Some(3113) | Some(3114) | Some(3135) => {
            format!("{msg}（与实例的通道已断开；本条未执行，重试会自动重连）")
        }
        _ => msg.to_string(),
    }
}

/// 语句尾部是不是 PL/SQL 的 `END`（允许 `END 过程名` 这种带名字的收尾）。
/// 只从右往左看两个词，且第二个词得是标识符，所以 `... VALUES (1)` 这类不会误判。
fn tail_is_plsql_end(body: &str) -> bool {
    let mut words = body.split_whitespace().rev();
    match words.next() {
        Some(w) if w.eq_ignore_ascii_case("END") => true,
        Some(w) if !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '#')) => {
            words.next().is_some_and(|x| x.eq_ignore_ascii_case("END"))
        }
        _ => false,
    }
}

/// 去掉语句尾部的分号与 SQL*Plus 的 `/`：单条 SQL 带着分号走协议会报
/// `ORA-00911: 无效字符`。但匿名块与带 PL/SQL 体的 DDL（`CREATE PROCEDURE … END;`）
/// 反过来要保留最后那个 `;`——去掉之后服务端按块没写完处理。
pub fn prepare_stmt(raw: &str) -> String {
    let mut s = raw.trim();
    while s.ends_with('/') {
        s = s[..s.len() - 1].trim_end();
    }
    let Some(body) = s.strip_suffix(';').map(|b| b.trim_end()) else {
        return s.to_string();
    };
    if tail_is_plsql_end(body) {
        return s.to_string();
    }
    while let Some(b) = s.strip_suffix(';') {
        s = b.trim_end();
    }
    s.to_string()
}

// ── 连接注册表 ────────────────────────────────────────────────────

/// 所有连接共用的小运行时：`block_on` 只阻塞调用线程，网络读写由工作线程驱动。
///
/// 两个工作线程是刻意的：语句跑在 `RT.spawn` 出去的任务里（见 `on_conn`），
/// 调用线程只在 `block_on` 上等结果和定时器。留两个线程，万一有任务在退出前
/// 还压着一点收尾工作，也不会把「等超时」这件事本身一起拖死。
static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("daro-oracle")
        .build()
        .expect("初始化 Oracle 运行时失败")
});

fn block_on<F: Future>(f: F) -> F::Output {
    RT.block_on(f)
}


/// `on_conn` 的三种结局。
enum RtOut<T> {
    Done(T),
    /// 预算用尽：任务已被中止（await 点上的 socket 读随之丢弃，连接内部锁释放）
    TimedOut,
    /// 任务内部 panic：当成断线处理，句柄不能再用
    Panicked,
}

/// 把 async 调用放到运行时线程上跑，最多等 `budget`。
///
/// 超时的处理就是「停止」按钮真正做的事，写清楚免得用户以为能秒停：
/// 1. oracle-rs 0.1.7 没有实现 TNS BREAK（`send_marker` 只在协议内部用），
///    没有语句级取消 API，也没有 `CALL_TIMEOUT` 之类的读超时可用；
/// 2. 所以 abort 那个任务：它下一次被唤醒时直接退场，压着的连接内部锁释放；
/// 3. 句柄 `mark_closed` 并从注册表摘掉（`broken = true` 让 `with_open_conn` /
///    `OracleTx` 去做），本函数返回后最后一个 `Arc<Connection>` 掉零，
///    `Connection` 的 inner 连同 `TcpStream` 一起 drop——socket 关闭；
/// 4. 服务端在下一个往返（回行 / 续取）时看到连接重置，终止服务器进程并回滚
///    这条语句。已经在 CPU 里跑死、既不取数也不回包的语句，要等它自己撞到网络
///    写入才停——这一段客户端控制不了，只能靠库端的 RESOURCE_MANAGER /
///    `SQLNET.SEND_TIMEOUT` 兜；
/// 5. 下一条语句走 `ensure` 重新登录，不会排在死句柄后面。
///
/// 没有走「第二条连接 `ALTER SYSTEM KILL SESSION`」：那要额外的 DBA 权限、
/// 还要从 `V$SESSION` 里猜哪条会话是我们挂住的这条，同用户多开连接时会误杀。
fn on_conn<T, F>(conn: &Arc<Connection>, budget: Duration, make: impl FnOnce(Arc<Connection>) -> F + Send + 'static) -> RtOut<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    // 结果走 oneshot 回传：`JoinHandle` 的 Future 只能按值轮询，而超时分支还要
    // 留着句柄去 abort。
    let (tx, rx) = tokio::sync::oneshot::channel::<T>();
    let owned = conn.clone();
    let handle = RT.spawn(async move {
        let _ = tx.send(make(owned).await);
    });
    // 定时器在 timeout 构造时就注册，必须留在 block_on 的异步块里：写在参数位
    // 会在没有运行时上下文的调用线程上 panic「there is no reactor running」。
    match RT.block_on(async move { tokio::time::timeout(budget, rx).await }) {
        Ok(Ok(v)) => RtOut::Done(v),
        // 发送端随任务一起没了 = 任务 panic：状态不可知，句柄标死
        Ok(Err(_)) => {
            conn.mark_closed();
            RtOut::Panicked
        }
        Err(_elapsed) => {
            // 中止并等到任务真的退场，否则它还压着连接内部锁，后面谁都进不去
            handle.abort();
            let _ = block_on(handle);
            conn.mark_closed();
            RtOut::TimedOut
        }
    }
}

/// 语句级别的封装：跑 `make`，超预算就返回带预算秒数的中文报错并标死句柄。
fn stmt_on<T, F>(conn: &Arc<Connection>, t0: Instant, label: &str, make: impl FnOnce(Arc<Connection>) -> F + Send + 'static) -> R<T>
where
    T: Send + 'static,
    F: Future<Output = std::result::Result<T, Error>> + Send + 'static,
{
    let budget = STMT_BUDGET.saturating_sub(t0.elapsed());
    if budget.is_zero() {
        conn.mark_closed();
        return Err(timed_out(label));
    }
    match on_conn(conn, budget, make) {
        RtOut::Done(Ok(v)) => Ok(v),
        RtOut::Done(Err(e)) => Err(Fail::from(e)),
        RtOut::Panicked => Err(Fail {
            broken: true,
            msg: format!("{label}执行时驱动内部出错（任务 panic），会话已作废，下一条语句会自动重连"),
        }),
        RtOut::TimedOut => Err(timed_out(label)),
    }
}

/// 超时文案：把预算秒数说进去，用户才知道该调哪个旋钮，而不是以为程序死了。
fn timed_out(label: &str) -> Fail {
    Fail {
        broken: true,
        msg: format!(
            "{label}超过 {secs} 秒未完成，已中断（本条语句随会话一起作废，下一条会自动重连）。\
             要放宽时限请设环境变量 DARO_ORACLE_STMT_SECS（当前 {secs} 秒）。",
            secs = STMT_BUDGET.as_secs()
        ),
    }
}

/// 连接名 → 一条 TNS 会话。`oracle_rs::Connection` 内部自带串行化，
/// 多个后台线程共用同一个句柄是安全的。
static CONNS: LazyLock<Mutex<HashMap<String, Arc<Connection>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn host_port(p: &Params) -> R<(String, u16)> {
    let host = p.host.trim();
    if host.is_empty() {
        return Err("Oracle 主机不能为空".into());
    }
    // TNS 描述符是另一套语法（(DESCRIPTION=(ADDRESS=...))），驱动只认
    // host / host:port，直接拒掉比默默截断好
    if host.starts_with('(') {
        return Err("不支持 TNS 描述符；请把主机、端口、服务名分开填".into());
    }
    if host.contains('/') {
        return Err("主机栏不要写实例名（host/实例）；服务名或 SID 填在「初始数据库」栏".into());
    }
    Ok((host.to_string(), if p.port == 0 { 1521 } else { p.port }))
}

fn config(p: &Params) -> R<Config> {
    let (host, port) = host_port(p)?;
    let service = p.service.trim();
    if service.is_empty() {
        return Err("Oracle 要填服务名（或 SID），填在「初始数据库」栏".into());
    }
    let user = p.user.trim();
    if user.is_empty() {
        return Err("Oracle 必须填用户名：驱动只支持口令认证，没有免密登录".into());
    }
    let cfg = if p.sid {
        Config::with_sid(host, port, service, user, &p.password)
    } else {
        Config::new(host, port, service, user, &p.password)
    };
    // 显式给登录时限：crate 默认 10 秒，主机名解析慢 / 跨机房时不够，
    // 而 0.1.7 的 `connect_with_config` 只在 transport 构造路径上用这个值，
    // 所以 `connect` 那边还要自己兜一层预算（见 `connect`）。
    Ok(cfg.connect_timeout(*CONNECT_BUDGET))
}

/// 登录后固定会话形态的 `ALTER SESSION`。
///
/// 为什么必须自己设而不是听服务端的：
/// - `NLS_NUMERIC_CHARACTERS` 决定 NUMBER 回包的文本分隔符。oracle-rs 把 NUMBER
///   按会话文本送回来（`Value::Number(..).value`），欧洲 / 南美默认值是 `', '`，
///   不钉死就会拿到 `1,5`，网格显示、导出、回写解析全乱；
/// - `NLS_DATE_FORMAT` / `NLS_TIMESTAMP_*` 决定任何以文本形态出现的日期
///   （`TO_CHAR`、`SELECT * FROM V$`、字符列里的时间戳）长什么样，也决定我们
///   送进去的裸串能不能解析；格式模型与 `fmt_date` / `fmt_timestamp` /
///   `value_expr` 用的是同一套；
/// - `NLS_CALENDAR` 不钉的话，希伯来 / 波斯日历的库里日期文本根本解析不回来。
///
/// 字符集口径（ZHS16GBK 之类的库要看这一段）：oracle-rs 0.1.7 的能力协商里
/// 客户端字符集写死 `charset::UTF8`、国家字符集 `UTF16`（`Capabilities::new`），
/// 也就是会话按 UTF8 谈。库端是 ZHS16GBK / GB18030 时靠服务端的透明转换过一遍，
/// 中文能用，但两条限制跑不掉：
/// 1. 服务端缺转换规则表（自定义字符集）时会直接报 ORA-12737 / 乱码；
/// 2. `VARCHAR2` 的字节语义与显示字符数不再一致，`SUBSTRB`、长度校验这类
///    按字节的 SQL 结果会和 SQL*Plus（NLS_LANG=SIMPLIFIED CHINESE_CHINA.ZHS16GBK）不同。
/// 会话级 `NLS_LANGUAGE` / `NLS_TERRITORY` 故意不动：那两项会影响服务端报错文案的
/// 语言，用户库上常按机构统一设定，驱动不该擅自改。
fn nls_sql() -> String {
    let pairs: &[(&str, &str)] = &[
        ("NLS_DATE_FORMAT", "YYYY-MM-DD HH24:MI:SS"),
        ("NLS_TIMESTAMP_FORMAT", "YYYY-MM-DD HH24:MI:SS.FF6"),
        ("NLS_TIMESTAMP_TZ_FORMAT", "YYYY-MM-DD HH24:MI:SS.FF6 TZHTZM"),
        ("NLS_NUMERIC_CHARACTERS", ". "),
        ("NLS_CALENDAR", "GREGORIAN"),
    ];
    let body = pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", lit(v)))
        .collect::<Vec<_>>()
        .join(" ");
    format!("ALTER SESSION SET {body}")
}

pub fn connect(p: &Params) -> R<Arc<Connection>> {
    let cfg = config(p)?;
    // 握手自己包一层预算：0.1.7 的 `connect_with_config` 用裸 `TcpStream::connect`
    // （不读 config.connect_timeout），监听地址黑洞时能挂到内核超时为止。
    let conn = match on_conn_static(*CONNECT_BUDGET, move || async move {
        Connection::connect_with_config(cfg).await.map(Arc::new)
    }) {
        RtOut::Done(Ok(c)) => c,
        RtOut::Done(Err(e)) => return Err(Fail::from(e)),
        RtOut::Panicked => {
            return Err(Fail {
                broken: true,
                msg: "Oracle 登录时驱动内部出错（任务 panic），请重试".to_string(),
            })
        }
        RtOut::TimedOut => {
            return Err(Fail {
                broken: true,
                msg: format!(
                    "Oracle 登录超过 {} 秒没有完成，已放弃。检查主机 / 端口是否可达、\
                     监听器是否起了这个服务名；要放宽时限请设 DARO_ORACLE_CONNECT_SECS。",
                    CONNECT_BUDGET.as_secs()
                ),
            })
        }
    };
    apply_nls(&conn);
    Ok(conn)
}

/// 把会话 NLS 钉成驱动依赖的形态。
///
/// 失败不拦连接：这五项都是会话级可改参数，真改不动的库（极少数锁定策略）也
/// 还能读写——只是日期 / 小数的文本形态要按服务端默认走，报错反而会把人挡在门外。
/// 断线类的失败照实抛出去，交给上层摘句柄。
fn apply_nls(conn: &Arc<Connection>) {
    let sql = nls_sql();
    match on_conn(conn, *CONNECT_BUDGET, move |c| async move { c.execute(&sql, &[]).await }) {
        RtOut::Done(Ok(_)) => {}
        RtOut::Done(Err(e)) => {
            if Fail::from(e).broken {
                eprintln!("Oracle 会话已断开，未能固定 NLS 参数");
            } else {
                eprintln!("Oracle 固定会话 NLS 参数失败（继续按服务端默认值工作）");
            }
        }
        RtOut::Panicked | RtOut::TimedOut => eprintln!("Oracle 固定会话 NLS 参数超时，按服务端默认值继续"),
    }
}

/// `connect` 用的超时壳：连接还没建起来，没有句柄可标死，只管 abort 任务。
fn on_conn_static<T, F>(budget: Duration, make: impl FnOnce() -> F + Send + 'static) -> RtOut<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel::<T>();
    let handle = RT.spawn(async move {
        let _ = tx.send(make().await);
    });
    // 定时器在 timeout 构造时就注册，必须留在 block_on 的异步块里：写在参数位
    // 会在没有运行时上下文的调用线程上 panic「there is no reactor running」。
    match RT.block_on(async move { tokio::time::timeout(budget, rx).await }) {
        Ok(Ok(v)) => RtOut::Done(v),
        Ok(Err(_)) => RtOut::Panicked,
        Err(_elapsed) => {
            handle.abort();
            let _ = block_on(handle);
            RtOut::TimedOut
        }
    }
}

pub fn open(key: &str, p: &Params) -> R<()> {
    let conn = connect(p)?;
    CONNS.lock().unwrap().insert(key.to_string(), conn);
    Ok(())
}

pub fn is_open(key: &str) -> bool {
    CONNS.lock().unwrap().contains_key(key)
}

/// 句柄还能不能用：oracle-rs 被服务端重置会话后，注册表里的 `Connection` 仍在，
/// 但内部状态已经不是 Ready，直接拿去跑下一条只会得到「会话已不可用」。
fn conn_usable(c: &Arc<Connection>) -> bool {
    !c.is_closed() && matches!(block_on(c.state()), ConnectionState::Ready)
}

pub fn ensure(key: &str, p: &Params) -> R<()> {
    let cached = CONNS.lock().unwrap().get(key).cloned();
    match cached {
        Some(c) if conn_usable(&c) => Ok(()),
        // 死句柄先摘掉再重登：读表页 / 跑脚本不该把「上一条语句打断了会话」抛给用户
        Some(_) => {
            close(key);
            open(key, p)
        }
        None => open(key, p),
    }
}

pub fn close(key: &str) {
    CONNS.lock().unwrap().remove(key);
}

/// 关掉某个连接前缀下的所有句柄（连接树收起 / 删除连接时用）。
pub fn close_prefix(prefix: &str) {
    let mut map = CONNS.lock().unwrap();
    map.retain(|k, _| !k.starts_with(prefix));
}

/// 「测试连接」：真登录一次并跑一条不碰任何对象的语句，用完就丢。
pub fn probe(p: &Params) -> R<()> {
    let conn = connect(p)?;
    stmt_on(&conn, started(), "SELECT 1 FROM DUAL 探测", move |c| async move {
        c.query("SELECT 1 FROM DUAL", &[]).await
    })?;
    Ok(())
}

/// 一条语句的计时起点（首包 + 续取 + LOB 预览共用同一份预算）。
fn started() -> Instant {
    Instant::now()
}

/// 目录查询入口：按连接名取会话（没有就登一次），把字典查询跑在它上面。
/// 与表页取数共用同一条句柄——目录刷新频繁，每次重登的开销比隔离的收益大。
pub fn dict<T>(key: &str, p: &Params, f: impl FnOnce(&Arc<Connection>) -> R<T>) -> Result<T, String> {
    with_conn(key, p, f).map_err(|e| explain(&e.msg))
}

fn with_conn<T>(key: &str, p: &Params, f: impl FnOnce(&Arc<Connection>) -> R<T>) -> R<T> {
    ensure(key, p)?;
    with_open_conn(key, f)
}

/// 只按缓存键执行：连接必须先 open / ensure 过。坏连接就地摘掉，重试才干净。
///
/// 这里跑的是 `ensure` 同一套可用性判定（`conn_usable`）：句柄被服务端重置过
/// 却还留在注册表里时，不先判一下就发语句，用户拿到的是驱动那句
/// 「connection not ready」，而不是「这条会话已废、下一条会自动重连」。
/// 语句失败之后也要回查一次状态——0.1.7 在很多库里答完 ORA 错就把会话整个
/// 重置掉，错误本身却不带断线标志（`OracleTx::execute` 早就是这么做的）。
fn with_open_conn<T>(key: &str, f: impl FnOnce(&Arc<Connection>) -> R<T>) -> R<T> {
    let c = CONNS.lock().unwrap().get(key).cloned();
    let Some(c) = c else {
        return Err("Oracle 连接已关闭".into());
    };
    // 标死的句柄连状态都不用查：直接摘掉报错，别让这条语句再撞一次
    if c.is_closed() {
        evict(&c, key);
        return Err(session_lost(None));
    }
    match f(&c) {
        Ok(v) => Ok(v),
        Err(e) => {
            if e.broken {
                evict(&c, key);
                return Err(e);
            }
            // 不带断线标志的报错：状态已经不是 Ready，说明会话随这条语句一起没了
            if conn_usable(&c) {
                return Err(e);
            }
            evict(&c, key);
            Err(session_lost(Some(e.msg)))
        }
    }
}

/// 摘掉句柄：调用方手里的 `Arc` 一放，最后一个引用掉零，socket 就关了——
/// 服务端要能在下一个往返看到连接重置，才可能把跑死的语句终止（见 `on_conn`）。
fn evict(c: &Arc<Connection>, key: &str) {
    c.mark_closed();
    CONNS.lock().unwrap().remove(key);
}

/// 「会话已不可用」的统一文案：`None` = 进门前就发现句柄是死的（本条没发出去）。
fn session_lost(prev: Option<String>) -> Fail {
    match prev {
        None => Fail {
            broken: true,
            msg: "Oracle 会话已不可用（上一条语句把它打断了），本条未执行；重试这条即可，会自动重新登录".to_string(),
        },
        Some(m) => Fail { broken: true, msg: format!("{m}（会话已随本条语句断开，下一条会自动重新登录）") },
    }
}

// ── 标识符 / 字面量 ───────────────────────────────────────────────

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Oracle 没有跨库三段名：`db` 栏是服务名，只参与登录；对象名只到模式为止。
/// 模式留空时用登录用户自己的模式，与 sqlplus 里不带前缀的写法一致。
pub fn qualify(_db: &str, schema: &str, table: &str) -> String {
    let schema = schema.trim();
    if schema.is_empty() {
        quote_ident(table)
    } else {
        format!("{}.{}", quote_ident(schema), quote_ident(table))
    }
}

/// 字典 SQL 里的模式名 / 表名常量：这些位置不能用绑定变量，只能拼字面量，
/// 所以单引号必须双写。
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 超长文本拆成若干 `'...'` 段，用 `||` 拼回去——Oracle 的字符字面量硬上限
/// 4000 字节，一整段发过去会 `ORA-01704`。
pub fn text_literal(text: &str) -> String {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_bytes = 0usize;
    for ch in text.chars() {
        let w = ch.len_utf8();
        // 单引号在 SQL 里占两个字节
        let need = w + if ch == '\'' { 1 } else { 0 };
        if cur_bytes + need > LITERAL_MAX_BYTES && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur.push(ch);
        cur_bytes += need;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    if chunks.is_empty() {
        return "''".to_string();
    }
    chunks
        .iter()
        .map(|c| format!("'{}'", c.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(" || ")
}

// ── 类型 / 值 → 网格 ─────────────────────────────────────────────

/// 目录里的类型文案（来自 `ALL_TAB_COLUMNS.DATA_TYPE`，本来就是 `VARCHAR2` /
/// `NUMBER` / `TIMESTAMP(6)` 这种写法）补上精度，与 Navicat 的列类型对齐。
pub fn column_type_text(data_type: &str, precision: Option<i64>, scale: Option<i64>, size: i64) -> String {
    let up = data_type.to_ascii_uppercase();
    match up.as_str() {
        "NUMBER" | "FLOAT" => match (precision, scale) {
            (Some(p), Some(s)) if p > 0 && s > 0 => format!("{data_type}({p},{s})"),
            (Some(p), _) if p > 0 => format!("{data_type}({p})"),
            _ => data_type.to_string(),
        },
        "VARCHAR2" | "NVARCHAR2" | "CHAR" | "NCHAR" | "RAW" | "VARCHAR" => {
            if size > 0 {
                format!("{data_type}({size})")
            } else {
                data_type.to_string()
            }
        }
        _ => data_type.to_string(),
    }
}

/// 列元数据：数值列右对齐 + 按数值排序；LONG / ROWID 之类的定位符列照样可编辑，
/// 只有 LOB 在网格里改不了（要读改写整个定位符），标成只读。
pub fn map_column(name: &str, data_type: &str, precision: Option<i64>, scale: Option<i64>, size: i64) -> ColMeta {
    let text = column_type_text(data_type, precision, scale, size);
    let mut meta = ColMeta::new(name, text.clone(), numeric_type_text(&text));
    let up = text.to_ascii_uppercase();
    meta.writable = !up.starts_with("CLOB") && !up.starts_with("BLOB") && !up.starts_with("BFILE")
        && !up.starts_with("LONG");
    meta
}

pub fn numeric_type_text(text: &str) -> bool {
    let up = text.to_ascii_uppercase();
    matches!(
        up.split('(').next().unwrap_or(""),
        "NUMBER" | "INTEGER" | "FLOAT" | "BINARY_FLOAT" | "BINARY_DOUBLE" | "DECIMAL" | "NUMERIC"
    )
}

fn numeric_type(ty: OracleType) -> bool {
    matches!(
        ty,
        OracleType::Number | OracleType::BinaryInteger | OracleType::BinaryFloat | OracleType::BinaryDouble
    )
}

/// 结果集列（用户自己写的 SQL）的类型文案：没有字典名，按协议的 `OracleType` 拼。
pub fn result_column_meta(col: &ColumnInfo) -> ColMeta {
    let ty = match col.oracle_type {
        OracleType::Number => {
            if col.precision > 0 && col.scale > 0 {
                format!("NUMBER({}, {})", col.precision, col.scale)
            } else if col.precision > 0 {
                format!("NUMBER({})", col.precision)
            } else {
                "NUMBER".to_string()
            }
        }
        OracleType::Varchar => format!("VARCHAR2({})", col.data_size),
        OracleType::Char => format!("CHAR({})", col.data_size),
        OracleType::Raw => format!("RAW({})", col.data_size),
        OracleType::Long => "LONG".to_string(),
        OracleType::LongRaw => "LONG RAW".to_string(),
        OracleType::Date => "DATE".to_string(),
        OracleType::Timestamp => format!("TIMESTAMP({})", col.scale.max(0)),
        OracleType::TimestampTz => format!("TIMESTAMP({}) WITH TIME ZONE", col.scale.max(0)),
        OracleType::TimestampLtz => {
            format!("TIMESTAMP({}) WITH LOCAL TIME ZONE", col.scale.max(0))
        }
        OracleType::IntervalYm => "INTERVAL YEAR TO MONTH".to_string(),
        OracleType::IntervalDs => "INTERVAL DAY TO SECOND".to_string(),
        OracleType::Rowid => "ROWID".to_string(),
        OracleType::Urowid => "UROWID".to_string(),
        OracleType::Clob => "CLOB".to_string(),
        OracleType::Blob => "BLOB".to_string(),
        OracleType::Bfile => "BFILE".to_string(),
        OracleType::BinaryFloat => "BINARY_FLOAT".to_string(),
        OracleType::BinaryDouble => "BINARY_DOUBLE".to_string(),
        OracleType::BinaryInteger => "BINARY_INTEGER".to_string(),
        OracleType::Boolean => "BOOLEAN".to_string(),
        OracleType::Json => "JSON".to_string(),
        OracleType::Vector => "VECTOR".to_string(),
        OracleType::Cursor => "REF CURSOR".to_string(),
        OracleType::Object => col.type_name.clone().unwrap_or_else(|| "OBJECT".to_string()),
    };
    let mut meta = ColMeta::new(col.name.clone(), ty, numeric_type(col.oracle_type));
    meta.writable = false; // 结果集的列没有可写依据（表达式 / 别名 / 聚合）
    meta
}

fn hex_text(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// NUMBER / BINARY_DOUBLE 的显示：整数值不要带 `.0`，否则同一列里 `1` 和
/// `1.0` 两种写法混着排。
pub fn float_text(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() { "NaN".to_string() } else if f > 0.0 { "INF".to_string() } else { "-INF".to_string() };
    }
    // Rust 的 {} 永远展开成十进制，1e300 会变成 300 位数字把格子撑爆
    let mag = f.abs();
    if mag >= 1e16 || (mag > 0.0 && mag < 1e-6) {
        return format!("{f:e}");
    }
    if f.fract() == 0.0 && mag < 9.007_199_254_740_991e6 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

pub fn fmt_date(d: &OracleDate) -> String {
    let mut s = format!("{:04}-{:02}-{:02}", d.year, d.month, d.day);
    // Oracle 的 DATE 永远带时间；整天 0 点也按 Navicat 的写法补全
    s.push_str(&format!(" {:02}:{:02}:{:02}", d.hour, d.minute, d.second));
    s
}

/// TIMESTAMP：小数秒按实际值给，尾随 0 去掉（`.100000` 该显示成 `.1`）；
/// 带时区的把偏移贴在后面。
pub fn fmt_timestamp(t: &OracleTimestamp) -> String {
    let frac = format!("{:06}", t.microsecond);
    let frac = frac.trim_end_matches('0');
    let mut s = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}{}",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        if frac.is_empty() { String::new() } else { format!(".{frac}") }
    );
    if t.tz_hour_offset != 0 || t.tz_minute_offset != 0 {
        let sign = if t.tz_hour_offset < 0 { '-' } else { '+' };
        s.push_str(&format!(
            " {sign}{:02}:{:02}",
            t.tz_hour_offset.unsigned_abs(),
            t.tz_minute_offset.unsigned_abs()
        ));
    }
    s
}

async fn cell_text(conn: &Connection, v: &Value, read_lob: bool) -> String {
    match v {
        Value::Null => NULL_TEXT.to_string(),
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => float_text(*f),
        Value::Number(n) => n.value.clone(),
        Value::Boolean(b) => (if *b { "1" } else { "0" }).to_string(),
        Value::Bytes(b) => hex_text(b),
        Value::Date(d) => fmt_date(d),
        Value::Timestamp(t) => fmt_timestamp(t),
        Value::RowId(r) => format!("{r}"),
        Value::Json(j) => j.to_string(),
        Value::Vector(_) => "<VECTOR>".to_string(),
        Value::Cursor(_) => "<REF CURSOR>".to_string(),
        Value::Collection(o) => format!("<{}>", o.type_name),
        Value::Lob(lob) => lob_text(conn, lob, read_lob).await,
    }
}

async fn lob_text(conn: &Connection, lob: &LobValue, read_lob: bool) -> String {
    let locator = match lob {
        LobValue::Inline(bytes) => {
            return if looks_binary(bytes) {
                hex_text(bytes)
            } else {
                String::from_utf8_lossy(bytes).to_string()
            };
        }
        LobValue::Empty => return "<空>".to_string(),
        LobValue::Null => return NULL_TEXT.to_string(),
        LobValue::Locator(l) => l,
    };
    let is_bin = locator.is_blob() || locator.is_bfile();
    let placeholder = |n: u64| {
        if is_bin {
            format!("<BLOB {n} 字节>")
        } else {
            format!("<CLOB {n} 字符>")
        }
    };
    let size = locator.size();
    if !read_lob {
        return placeholder(size);
    }
    let want = LOB_PREVIEW_CHARS.min(size.max(1));
    let data = match conn.read_lob_range(locator, 1, want).await {
        Ok(d) => d,
        // 定位符读不出来（临时 LOB 已回收等）也要有东西显示，别整格空白
        Err(_) => return placeholder(size),
    };
    match data {
        LobData::Bytes(b) => {
            let mut s = hex_text(&b);
            if size > want {
                s.push_str(&format!("…(共 {size} 字节)"));
            }
            s
        }
        LobData::String(s) => {
            let mut out = s;
            if size > want {
                out.push_str(&format!("…(共 {size} 字符)"));
            }
            out
        }
    }
}

/// 内联回来的小 LOB 不带类型信息，只能按字节本身判：含控制字符就当二进制。
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b < 9 || (*b > 13 && *b < 32))
}

/// 结果集 → 网格文本。LOB 正文只给前 `LOB_PREVIEW_ROWS` 行：每个定位符要额外
/// 一次网络往返，整页都读会把打开表页拖死。
async fn rows_to_grid(conn: &Connection, rows: &[Row], width: usize) -> Vec<Vec<String>> {
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let read_lob = i < LOB_PREVIEW_ROWS;
        let mut cells = Vec::with_capacity(width);
        for c in 0..width {
            cells.push(match row.get(c) {
                Some(v) => cell_text(conn, v, read_lob).await,
                None => NULL_TEXT.to_string(),
            });
        }
        out.push(cells);
    }
    out
}

// ── 语句执行的时间预算 ────────────────────────────────────────────

/// 查询：首包受 `t0` 起算的语句预算约束。
fn query_on(conn: &Arc<Connection>, t0: Instant, sql: &str, label: &str) -> R<QueryResult> {
    let sql = sql.to_string();
    stmt_on(conn, t0, label, move |c| async move { c.query(&sql, &[]).await })
}

/// 续取一页（`fetch_more`）：与首包共用同一条语句的预算，翻页总量不会超支。
fn fetch_on(conn: &Arc<Connection>, t0: Instant, id: u16, cols: Vec<ColumnInfo>, want: u32, label: &str) -> R<QueryResult> {
    stmt_on(conn, t0, label, move |c| async move { c.fetch_more(id, &cols, want).await })
}

/// 不取结果的语句（DML / DDL / PL/SQL 块）：回影响行数。
fn exec_on(conn: &Arc<Connection>, t0: Instant, sql: String, label: &str) -> R<u64> {
    stmt_on(conn, t0, label, move |c| async move { c.execute(&sql, &[]).await.map(|r| r.rows_affected) })
}

fn plsql_on(conn: &Arc<Connection>, t0: Instant, sql: String, label: &str) -> R<u64> {
    stmt_on(conn, t0, label, move |c| async move { c.execute_plsql(&sql, &[]).await.map(|r| r.rows_affected) })
}

/// 提交 / 回滚：这两条也是往服务端发（round-trip），会话死了会一样挂住，
/// 所以同样受语句预算管（超时就按会话已废处理，由调用方摘句柄）。
fn finish_on(conn: &Arc<Connection>, t0: Instant, commit: bool) -> R<()> {
    let label = if commit { "提交" } else { "回滚" };
    stmt_on(conn, t0, label, move |c| async move {
        if commit {
            c.commit().await
        } else {
            c.rollback().await
        }
    })
}

/// 提交 / 回滚另起一份预算：它是独立的一次往返。拿整批的剩余时间去做，
/// 会出现「语句刚好用光时限、这一批明明写得上库却在提交这步判超时」，
/// 回滚更是要尽力做完的一步（做不到才轮到服务端随断线自己回滚）。
fn finish_step(conn: &Arc<Connection>, commit: bool) -> R<()> {
    finish_on(conn, started(), commit)
}

// ── 取数 ─────────────────────────────────────────────────────────

/// 表页取数的 SQL（状态栏也展示这条）。
///
/// 无排序时不补 ORDER BY：Oracle 的 `FETCH NEXT` 在没有排序时取哪几行由访问
/// 路径决定，翻页确实可能重复 / 漏行，但按主键排序大表要先排全表——比翻页
/// 偶发重行重得多。用户点列头排序就会带上 ORDER BY。
pub fn select_table_sql(
    cols: &[ColMeta],
    db: &str,
    schema: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    limit: usize,
    offset: usize,
) -> String {
    page_sql(cols, db, schema, table, where_sql, orders, limit, offset, false)
}

/// 同上，但尾巴上多带一个 `ROWID AS "DARO$ROWID"`：无主键 / 主键是空白填充
/// CHAR 的表要靠它当行身份才能写回。取完数这一列就摘掉，网格列形不变。
pub fn select_table_sql_rowid(
    cols: &[ColMeta],
    db: &str,
    schema: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    limit: usize,
    offset: usize,
) -> String {
    page_sql(cols, db, schema, table, where_sql, orders, limit, offset, true)
}

fn page_sql(
    cols: &[ColMeta],
    db: &str,
    schema: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    limit: usize,
    offset: usize,
    with_rowid: bool,
) -> String {
    let mut list: Vec<String> = if cols.is_empty() {
        // 列形未知又要 ROWID：`SELECT *, ROWID` 不是合法写法，得给表起别名
        if with_rowid {
            vec![format!("{}.*", quote_ident(TABLE_ALIAS))]
        } else {
            vec!["*".to_string()]
        }
    } else {
        cols.iter().map(|c| quote_ident(&c.name)).collect()
    };
    if with_rowid {
        list.push(format!("ROWID AS {}", quote_ident(ROWID_COL)));
    }
    let list = list.join(", ");
    let from = if cols.is_empty() && with_rowid {
        format!("{} {}", qualify(db, schema, table), quote_ident(TABLE_ALIAS))
    } else {
        qualify(db, schema, table)
    };
    let order_part = if orders.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = orders
            .iter()
            .map(|(c, asc)| format!("{} {}", quote_ident(c), if *asc { "ASC" } else { "DESC" }))
            .collect();
        format!(" ORDER BY {}", parts.join(", "))
    };
    let where_part = where_sql.map(|w| format!(" WHERE {w}")).unwrap_or_default();
    let fetched = format!("FETCH NEXT {} ROWS ONLY", limit.clamp(1, QUERY_ROW_LIMIT));
    format!(
        "SELECT {list} FROM {from}{where_part}{order_part} OFFSET {offset} ROWS {fetched}"
    )
}

/// 一页取数的回包 → 网格：列形 + 行 + 行身份。`has_more_rows` 说明服务端还留着
/// 行，页大小按上限截。
///
/// `rowid_key` 为真时，回包最后一列是 `page_sql` 挂上去的 ROWID：行身份取它，
/// 这一列不进网格（列形与不带行号时逐字节一致）。
fn page_of(conn: &Arc<Connection>, t0: Instant, res: Arc<QueryResult>, columns: Vec<ColMeta>, rowid_key: bool) -> R<SelectPage> {
    let width = res.columns.len().max(columns.len());
    let rows = stmt_on(conn, t0, "结果转网格", {
        let res = res.clone();
        move |c| async move { Ok(rows_to_grid(&c, &res.rows, width).await) }
    })?;
    let base = columns.len();
    let mut out = SelectPage {
        fetch_ms: 0,
        columns,
        rows,
        // 行身份直接取网格里已渲染好的键格：写回 WHERE 用的就是这个文本，
        // 再去摸一遍原始 Value 只会多一套口径
        keys: Vec::new(),
        truncated: res.has_more_rows,
    };
    if rowid_key {
        // ROWID 那列取完就摘：网格列形、可编辑性都不许多出一列来
        out.keys = out
            .rows
            .iter()
            .map(|row| vec![row.last().cloned().unwrap_or_else(|| NULL_TEXT.to_string())])
            .collect();
        for row in out.rows.iter_mut() {
            if row.len() > base {
                row.pop();
            }
        }
    } else {
        let pk: Vec<usize> = out.columns.iter().enumerate().filter(|(_, c)| c.pk).map(|(i, _)| i).collect();
        out.keys = out
            .rows
            .iter()
            .map(|row| pk.iter().map(|&i| row.get(i).cloned().unwrap_or_else(|| NULL_TEXT.to_string())).collect())
            .collect();
    }
    Ok(out)
}

/// 标量值 → 文本（目录里的名字 / 数字都用它；LOB 不参与目录名）。
fn value_scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => float_text(*f),
        Value::Number(n) => n.value.clone(),
        Value::Date(d) => fmt_date(d),
        Value::Timestamp(t) => fmt_timestamp(t),
        Value::Bytes(b) => hex_text(b),
        Value::Null => NULL_TEXT.to_string(),
        other => other.to_string(),
    }
}

/// 目录 SQL 的第一列 → 名字清单。
fn names_of(res: &QueryResult) -> Vec<String> {
    res.rows
        .iter()
        .filter_map(|row| match row.get(0) {
            Some(Value::Null) | None => None,
            Some(v) => Some(value_scalar(v)),
        })
        .collect()
}

/// 表页取数：先查目录拿列形，再按两段限定名取一页。
///
/// 列形来自 `table_shape`（同义词已解到基表）。行身份按同一趟字典结果决定：
/// 有非填充型主键就用主键格，否则（无主键 / CHAR 填充主键 / IOT 之类拿不到
/// ROWID 的表另说）用 ROWID，见 `rowid_identity`。
#[allow(clippy::too_many_arguments)]
pub fn select_table(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    offset: usize,
    limit: usize,
) -> Result<SelectPage, String> {
    with_conn(key, p, |c| {
        let t0 = started();
        let shape = table_shape(c, t0, schema, table)?;
        // `FETCH NEXT` 已经把行数掐死了，服务端不会再说「还有行」——多要一行才
        // 判得出这页是不是被页大小截的（那行不进网格）
        let cap = limit.max(1);
        let sql = if shape.rowid_key {
            select_table_sql_rowid(&shape.cols, db, &shape.owner, &shape.name, where_sql, orders, cap + 1, offset)
        } else {
            select_table_sql(&shape.cols, db, &shape.owner, &shape.name, where_sql, orders, cap + 1, offset)
        };
        let res = Arc::new(query_on(c, t0, &sql, "取数")?);
        let has_more = res.has_more_rows;
        let mut page = page_of(c, t0, res, shape.cols, shape.rowid_key)?;
        page.truncated = page.rows.len() > cap || has_more;
        page.rows.truncate(cap);
        page.keys.truncate(cap);
        Ok(page)
    })
    .map_err(|e| e.msg)
}

/// 当前筛选条件下的总行数。
pub fn count_table(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    where_sql: Option<&str>,
) -> Result<usize, String> {
    let where_part = where_sql.map(|w| format!(" WHERE {w}")).unwrap_or_default();
    let sql = format!("SELECT COUNT(*) AS CNT FROM {}{where_part}", qualify(db, schema, table));
    with_conn(key, p, |c| {
        let res = query_on(c, started(), &sql, "计数")?;
        let row = res.rows.first().ok_or(Fail::msg("COUNT 没回行"))?;
        let n = match row.get(0) {
            Some(Value::Integer(i)) => *i,
            Some(Value::Number(num)) => num.value.parse().unwrap_or(0),
            Some(other) => other.to_string().parse().unwrap_or(0),
            None => 0,
        };
        Ok(n.max(0) as usize)
    })
    .map_err(|e| e.msg)
}

// ── 目录查询 ─────────────────────────────────────────────────────

/// 目录报错在 oracle-rs 0.1.7 上常常丢 ORA 编号（见 `db_err` 的重置协议分支），
/// 这时把是哪条字典查询折进文案，用户和工单才有据可查；有编号就不加这句噪音。
/// 会话已废 / 超时的错不挂：那两句要说的是「连接的事」，SQL 片段只会冲淡重点。
fn catalog_err(mut f: Fail, sql: &str) -> Fail {
    if !f.broken && ora_code(&f.msg).is_none() {
        let head: String = sql.trim().chars().take(220).collect();
        f.msg = format!("{}（字典查询：{head}）", f.msg);
    }
    f
}

/// 在当前会话上跑一条目录 SQL，取回整个结果（目录结果都是几百行级别）。
fn catalog(conn: &Arc<Connection>, sql: &str) -> R<Vec<String>> {
    let t0 = started();
    // 目录查询要跑完服务端剩下的页：驱动预取一批就够，超过的部分用 fetch_more 续
    let mut res = query_on(conn, t0, sql, "目录查询").map_err(|e| catalog_err(e, sql))?;
    let mut names = names_of(&res);
    while res.has_more_rows && names.len() < 20_000 {
        let id = res.cursor_id;
        res = fetch_on(conn, t0, id, res.columns.clone(), 1000, "目录查询续取")
            .map_err(|e| catalog_err(e, sql))?;
        names.extend(names_of(&res));
    }
    Ok(names)
}

/// 一条连接只对应一个服务，所以「数据库」节点就是登录时选的那个服务：
/// `DB_NAME` 不需要任何权限，也不会因为看不到 `V$` 而空着。
pub fn try_list_databases(conn: &Arc<Connection>) -> R<Vec<String>> {
    let sql = "SELECT SYS_CONTEXT('USERENV', 'DB_NAME') AS DB FROM DUAL";
    let res = query_on(conn, started(), sql, "目录查询").map_err(|e| catalog_err(e, sql))?;
    let name = res
        .rows
        .first()
        .and_then(|r| r.get(0))
        .filter(|v| !matches!(v, Value::Null))
        .map(value_scalar)
        .unwrap_or_default();
    Ok(if name.is_empty() { Vec::new() } else { vec![name] })
}

/// 模式 = 用户。`ALL_USERS` 任何登录都能读；系统用户按名单挡掉（12c 才有
/// `ORACLE_MAINTAINED` 列，挡这个名字表在 11g~23c 都成立）。
pub fn try_list_schemas(conn: &Arc<Connection>) -> R<Vec<String>> {
    Ok(catalog(conn, "SELECT USERNAME FROM ALL_USERS ORDER BY USERNAME")?
        .into_iter()
        .filter(|u| !SYSTEM_SCHEMAS.iter().any(|s| s.eq_ignore_ascii_case(u)))
        .collect())
}

pub fn try_list_tables(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
    catalog(
        conn,
        &format!(
            "SELECT TABLE_NAME FROM ALL_TABLES WHERE OWNER = {} ORDER BY TABLE_NAME",
            lit(schema)
        ),
    )
}

pub fn try_list_views(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
    catalog(
        conn,
        &format!("SELECT VIEW_NAME FROM ALL_VIEWS WHERE OWNER = {} ORDER BY VIEW_NAME", lit(schema)),
    )
}

/// 物化视图名在 `ALL_MVIEWS` 里叫 `MVIEW_NAME`（本机 23c 字典实测；写成
/// `MATERIALIZED_VIEW_NAME` 是 ORA-00904，服务端还会顺手把会话重置掉）。
pub fn try_list_matviews(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
    catalog(
        conn,
        &format!("SELECT MVIEW_NAME FROM ALL_MVIEWS WHERE OWNER = {} ORDER BY MVIEW_NAME", lit(schema)),
    )
}

/// 函数 / 过程 / 包一起列：`ALL_PROCEDURES` 一包一行外层 + 每过程一行，
/// 只取包级对象名，避免同一个包在树里出现多次。
pub fn try_list_routines(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
    catalog(
        conn,
        &format!(
            "SELECT DISTINCT OBJECT_NAME FROM ALL_PROCEDURES WHERE OWNER = {} \
             AND PROCEDURE_NAME IS NULL ORDER BY OBJECT_NAME",
            lit(schema)
        ),
    )
}

/// 对象名可能是同义词：字典里的列形 / 主键 / 类型都挂在基表上，取数之前先解一层。
/// 同义词指同义词的链跟到 5 跳为止（Oracle 自己的解析上限是 8 层对象名）。
/// 返回 (基表模式, 基表名)；对象不存在或看不见时报中文错。
fn resolve_target(conn: &Arc<Connection>, t0: Instant, schema: &str, table: &str) -> R<(String, String)> {
    let mut owner = schema.to_string();
    let mut name = table.to_string();
    for _ in 0..5 {
        let sql = format!(
            "SELECT OBJECT_TYPE FROM ALL_OBJECTS WHERE OWNER = {} AND OBJECT_NAME = {} \
             AND OBJECT_TYPE IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW', 'SYNONYM')",
            lit(&owner),
            lit(&name)
        );
        let res = query_on(conn, t0, &sql, "目录查询").map_err(|e| catalog_err(e, &sql))?;
        let kind = res.rows.first().and_then(|r| r.get(0)).map(value_scalar).unwrap_or_default();
        match kind.as_str() {
            "TABLE" | "VIEW" | "MATERIALIZED VIEW" => return Ok((owner, name)),
            "SYNONYM" => {
                let syn = format!(
                    "SELECT TABLE_OWNER, TABLE_NAME FROM ALL_SYNONYMS WHERE OWNER = {} AND SYNONYM_NAME = {}",
                    lit(&owner),
                    lit(&name)
                );
                let sres = query_on(conn, t0, &syn, "目录查询").map_err(|e| catalog_err(e, &syn))?;
                let base = sres.rows.first().and_then(|r| {
                    match (r.get(0), r.get(1)) {
                        (Some(Value::String(o)), Some(Value::String(n))) => Some((o.clone(), n.clone())),
                        _ => None,
                    }
                });
                match base {
                    Some((o, n)) => {
                        owner = o;
                        name = n;
                    }
                    None => break,
                }
            }
            // 字典里根本没有这个名字（或当前用户看不见）
            _ => break,
        }
    }
    Err(format!("目录里找不到 {schema}.{table}（表 / 视图不存在，或当前用户没有它的权限）").into())
}

/// 字典里这个对象是什么形态（决定能不能用 ROWID 定位行）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableKind {
    /// 普通堆表：有 ROWID，能写回
    Heap,
    /// 表但不是堆表（IOT / 簇表 / 嵌套表 / 外部表）：ROWID 不可靠，只认主键
    Other,
    /// 视图 / 物化视图：不能直接编辑
    View,
}

/// 对象的形态。一条 SQL 判完，省得 `ALL_TABLES` / `ALL_VIEWS` / `ALL_MVIEWS`
/// 各跑一趟（这条在每次翻页 / 每次写回都要走）。
fn table_kind(conn: &Arc<Connection>, t0: Instant, schema: &str, table: &str) -> R<TableKind> {
    let (owner, name) = resolve_target(conn, t0, schema, table)?;
    kind_of(conn, t0, &owner, &name)
}

/// 同上，但对象名已经解到基表（`table_shape` 自己解过，不该再花一趟往返）。
fn kind_of(conn: &Arc<Connection>, t0: Instant, owner: &str, name: &str) -> R<TableKind> {
    let o = lit(owner);
    let n = lit(name);
    let sql = format!(
        "SELECT CASE \
             WHEN EXISTS (SELECT 1 FROM ALL_VIEWS WHERE OWNER = {o} AND VIEW_NAME = {n}) THEN 'V' \
             WHEN EXISTS (SELECT 1 FROM ALL_MVIEWS WHERE OWNER = {o} AND MVIEW_NAME = {n}) THEN 'V' \
             WHEN EXISTS (SELECT 1 FROM ALL_TABLES WHERE OWNER = {o} AND TABLE_NAME = {n} \
                          AND IOT_TYPE IS NULL AND CLUSTER_NAME IS NULL) THEN 'T' \
             WHEN EXISTS (SELECT 1 FROM ALL_TABLES WHERE OWNER = {o} AND TABLE_NAME = {n}) THEN 'X' \
             ELSE 'N' END AS KIND FROM DUAL"
    );
    let res = query_on(conn, t0, &sql, "目录查询").map_err(|e| catalog_err(e, &sql))?;
    match res.rows.first().and_then(|r| r.get(0)).map(value_scalar).as_deref() {
        Some("T") => Ok(TableKind::Heap),
        Some("X") => Ok(TableKind::Other),
        Some("V") => Ok(TableKind::View),
        // 字典里根本没有：与旧版 `is_view` 同一句文案，别假造服务端编号
        _ => Err(format!("「{owner}.{name}」已不存在（结构被改过？请刷新）").into()),
    }
}

/// 表页 / 写回共用的「列形 + 行身份形态」。
struct RowShape {
    /// 同义词解开后的基表
    owner: String,
    name: String,
    cols: Vec<ColMeta>,
    /// 行身份用 ROWID：无主键，或主键里有空白填充的 CHAR / NCHAR，且对象是堆表
    rowid_key: bool,
}

/// 表页 / 设计器要的列形：类型文案 + 精度 + 可空 + 主键标记。
///
/// 主键靠 `ALL_CONSTRAINTS`（类型 P）连 `ALL_CONS_COLUMNS` 拿列名，再回落到列名比对，
/// 比在 SQL 里做相关子查询少一次全表扫描。
pub fn try_table_columns(conn: &Arc<Connection>, schema: &str, table: &str) -> R<Vec<ColMeta>> {
    Ok(table_shape(conn, started(), schema, table)?.cols)
}

/// 列形 + 行身份：一次目录往返里把「基表名 / 列形 / 主键 / 能不能用 ROWID」拿全。
/// `t0` 让这几条字典查询共用同一份语句预算。
fn table_shape(conn: &Arc<Connection>, t0: Instant, schema: &str, table: &str) -> R<RowShape> {
    let (owner, name) = resolve_target(conn, t0, schema, table)?;
    let sql = format!(
        "SELECT COLUMN_NAME, DATA_TYPE, DATA_PRECISION, DATA_SCALE, DATA_LENGTH, NULLABLE \
         FROM ALL_TAB_COLUMNS WHERE OWNER = {} AND TABLE_NAME = {} ORDER BY COLUMN_ID",
        lit(&owner),
        lit(&name)
    );
    let res = query_on(conn, t0, &sql, "目录查询").map_err(|e| catalog_err(e, &sql))?;
    if res.rows.is_empty() {
        // 目录里查不到就是「不存在或看不见」，不假造服务端编号
        return Err(format!(
            "目录里找不到 {}.{}（表 / 视图不存在，或当前用户没有它的权限）",
            schema, table
        )
        .into());
    }
    let pk = primary_key(conn, t0, &owner, &name)?;
    let mut out = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let cell = |i: usize| -> Option<String> {
            match row.get(i)? {
                Value::Null => None,
                v => Some(value_scalar(v)),
            }
        };
        let Some(col_name) = cell(0) else { continue };
        let ty = cell(1).unwrap_or_else(|| "UNKNOWN".to_string());
        let precision = cell(2).and_then(|s| s.parse::<i64>().ok());
        let scale = cell(3).and_then(|s| s.parse::<i64>().ok());
        let size = cell(4).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let mut meta = map_column(&col_name, &ty, precision, scale, size);
        meta.pk = pk.iter().any(|c| c.eq_ignore_ascii_case(&col_name));
        // 可空性不参与写回判定（NOT NULL 由服务端报错兜底），但无主键表要能在
        // 树里显示「不可写」，交给上层的 pk 空判定
        out.push(meta);
    }
    // ROWID 只在堆表上稳定可得（IOT 回的是受限行号，驱动按物理 rowid 解会错位），
    // 判一次字典；不需要行号身份时一趟都不多跑。
    let rowid_key = rowid_identity(&out) && matches!(kind_of(conn, t0, &owner, &name), Ok(TableKind::Heap));
    Ok(RowShape { owner, name, cols: out, rowid_key })
}

/// 行身份该不该用 ROWID：
/// - 没有主键：旧版直接拒绝编辑，其实堆表的 ROWID 就是现成的行身份；
/// - 主键里有 `CHAR` / `NCHAR`：定长空白填充，网格里取回的键值带一串尾随空格，
///   单元格一编辑（`value_expr` 会 trim）就变成另一个值，等值 WHERE 匹不上，
///   写回报「这行已经被别人改过或删掉」——改走 ROWID。
/// 混合主键（NUMBER + CHAR）也按 ROWID：填充那一段同样会错。
pub fn rowid_identity(cols: &[ColMeta]) -> bool {
    let pk: Vec<&ColMeta> = cols.iter().filter(|c| c.pk).collect();
    pk.is_empty() || pk.iter().any(|c| blank_padded(&c.ty))
}

/// 定长空白填充类型（`CHAR(10)` / `NCHAR(2)` 这种带宽度的写法）。
pub fn blank_padded(type_text: &str) -> bool {
    let head = type_text.to_ascii_uppercase();
    let head = head.split('(').next().unwrap_or("").trim();
    head == "CHAR" || head == "NCHAR"
}

/// ROWID 文本形态校验：扩展行号固定 18 字符、字母表是 base64（`A-Za-z0-9+/`）。
/// 挡住空串 / `NULL` / 被人手改过的键值——拿它去比 ROWID 只会白跑一趟网络。
pub fn is_rowid_text(s: &str) -> bool {
    s.len() == 18 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
}

fn primary_key(conn: &Arc<Connection>, t0: Instant, schema: &str, table: &str) -> R<Vec<String>> {
    let sql = format!(
        "SELECT cc.COLUMN_NAME FROM ALL_CONSTRAINTS c, ALL_CONS_COLUMNS cc \
         WHERE c.OWNER = {} AND c.TABLE_NAME = {} AND c.CONSTRAINT_TYPE = 'P' \
         AND cc.OWNER = c.OWNER AND cc.CONSTRAINT_NAME = c.CONSTRAINT_NAME ORDER BY cc.POSITION",
        lit(schema),
        lit(table)
    );
    Ok(query_on(conn, t0, &sql, "目录查询").map(|r| names_of(&r)).unwrap_or_default())
}

/// 模式内「表 → 列」全量：跨表复制 / 结构同步要用，一条 SQL 拿完免得 N+1。
pub fn all_columns_by_table(conn: &Arc<Connection>, schema: &str) -> Vec<(String, Vec<String>)> {
    let sql = format!(
        "SELECT TABLE_NAME, COLUMN_NAME FROM ALL_TAB_COLUMNS WHERE OWNER = {} ORDER BY TABLE_NAME, COLUMN_ID",
        lit(schema)
    );
    let res = match query_on(conn, started(), &sql, "目录查询") {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for row in &res.rows {
        let (Some(table), Some(col)) = (row.get(0), row.get(1)) else { continue };
        if matches!(table, Value::Null) || matches!(col, Value::Null) {
            continue;
        }
        let (Value::String(t), Value::String(c)) = (table, col) else { continue };
        match out.last_mut() {
            Some((prev, cols)) if prev == t => cols.push(c.clone()),
            _ => out.push((t.clone(), vec![c.clone()])),
        }
    }
    out
}

/// 表约束分组成 `TableParts`（目录树的索引 / 外键 / 检查 / 触发器节点）。
/// 返回 (indexes, fks, uniques, checks, triggers)，空组由上层留占位。
pub fn try_table_parts(conn: &Arc<Connection>, schema: &str, table: &str) -> R<(Vec<String>, Vec<String>, Vec<String>, Vec<String>, Vec<String>)> {
    // 同义词节点展开出来的也是基表的索引 / 约束，不然树里全是空节点
    let t0 = started();
    let (base_owner, base_name) = resolve_target(conn, t0, schema, table)?;
    let owner = lit(&base_owner);
    let tab = lit(&base_name);
    // 只取「独立索引」：主键 / 唯一约束背后的索引由约束节点显示，同一颗索引
    // 不能在树里出现两次。ALL_INDEXES 没有 CONSTRAINT_TYPE 列，得回查
    // ALL_CONSTRAINTS 的 INDEX_OWNER / INDEX_NAME。
    let indexes = catalog(
        conn,
        &format!(
            "SELECT i.INDEX_NAME FROM ALL_INDEXES i WHERE i.TABLE_OWNER = {owner} \
             AND i.TABLE_NAME = {tab} AND NOT EXISTS (SELECT 1 FROM ALL_CONSTRAINTS c \
             WHERE c.INDEX_OWNER = i.OWNER AND c.INDEX_NAME = i.INDEX_NAME) \
             ORDER BY i.INDEX_NAME"
        ),
    )?;
    let cons = |kind: char| -> R<Vec<String>> {
        catalog(
            conn,
            &format!(
                "SELECT CONSTRAINT_NAME FROM ALL_CONSTRAINTS WHERE OWNER = {owner} AND TABLE_NAME = {tab} \
                 AND CONSTRAINT_TYPE = '{}' ORDER BY CONSTRAINT_NAME",
                kind
            ),
        )
    };
    let triggers = catalog(
        conn,
        &format!(
            "SELECT TRIGGER_NAME FROM ALL_TRIGGERS WHERE TABLE_OWNER = {owner} AND TABLE_NAME = {tab} ORDER BY TRIGGER_NAME"
        ),
    )?;
    Ok((indexes, cons('R')?, cons('U')?, cons('C')?, triggers))
}

// ── 执行 ─────────────────────────────────────────────────────────

/// 只读语句的开头关键字：这些走 `query()` 拿结果集，其余一律当写操作。
/// Oracle 没有 `SHOW`，`DESC` 是 SQL*Plus 命令而不是 SQL，都不在这里。
pub fn query_is_select(stmt: &str) -> bool {
    let head = stmt
        .trim_start_matches(['(', '\n', '\t', ' ', ';'])
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(head.as_str(), "SELECT" | "WITH")
}

/// PL/SQL 匿名块必须走 `execute_plsql` 的消息通道：用普通 `execute` 发过去，
/// 服务端会直接断开连接（oracle-rs 回的是「可能是绑了临时 LOB」那种误导文案）。
fn is_plsql_block(sql: &str) -> bool {
    Statement::new(sql).is_plsql()
}

/// 在一条连接上跑一句（已去掉尾部分号 / `/`）。`commit` 为 false 时不提交，
/// 交给常驻事务收尾。整句（含续取、结果转换、提交）共用一份语句预算。
fn exec_stmt(conn: &Arc<Connection>, sql: &str, max_rows: usize, commit: bool) -> R<ExecOutcome> {
    let t0 = started();
    if query_is_select(sql) {
        let res = Arc::new(run_query(conn, t0, sql, max_rows)?);
        let cols = default_cols(&res);
        let mut page = page_of(conn, t0, res, cols, false)?;
        let capped = page.rows.len().min(max_rows.max(1));
        let truncated = page.rows.len() > capped;
        page.rows.truncate(capped);
        page.keys.truncate(capped);
        let note = if truncated { format!("结果按 {capped} 行截断") } else { String::new() };
        Ok(ExecOutcome { select: Some(page), affected: 0, message: note })
    } else {
        let plsql = is_plsql_block(sql);
        let n = if plsql {
            plsql_on(conn, t0, sql.to_string(), "执行 PL/SQL 块")?
        } else {
            exec_on(conn, t0, sql.to_string(), "执行语句")?
        };
        if commit {
            finish_step(conn, true)?;
        }
        let message = if plsql {
            "PL/SQL 块执行完成".to_string()
        } else {
            format!("{n} 行已执行")
        };
        Ok(ExecOutcome { select: None, affected: n as usize, message })
    }
}

/// 跑一条语句，拿回驱动给的全部信息（列形 + 行 + 影响行数）。
///
/// 写操作补一次 `COMMIT`：oracle-rs 默认不自动提交，不补这一下，界面报「已写入」
/// 而库里没变，等于静默丢数据。
fn execute_on(conn: &Arc<Connection>, stmt: &str, max_rows: usize) -> R<ExecOutcome> {
    let sql = prepare_stmt(stmt);
    if sql.is_empty() {
        return Ok(ExecOutcome { select: None, affected: 0, message: String::new() });
    }
    exec_stmt(conn, &sql, max_rows, true)
}

/// 结果集的列形：用户自己写的 SQL 没有字典可查，按协议的描述给。
fn default_cols(res: &QueryResult) -> Vec<ColMeta> {
    res.columns.iter().map(result_column_meta).collect()
}

/// 跑查询并按 `max_rows` 续取：驱动一次预取一批，剩下的靠 `fetch_more`。
/// 首包 + 每一批续取都记在 `t0` 起算的同一份预算里，超了就断线重来。
fn run_query(conn: &Arc<Connection>, t0: Instant, sql: &str, max_rows: usize) -> R<QueryResult> {
    let want = max_rows.clamp(1, QUERY_ROW_LIMIT);
    let mut res = query_on(conn, t0, sql, "查询")?;
    while res.has_more_rows && res.rows.len() < want {
        let id = res.cursor_id;
        let more = fetch_on(conn, t0, id, res.columns.clone(), (want - res.rows.len()) as u32, "查询续取")?;
        if more.rows.is_empty() {
            break;
        }
        res.rows.extend(more.rows);
        res.has_more_rows = more.has_more_rows;
        res.cursor_id = more.cursor_id;
    }
    Ok(res)
}

pub fn execute_stmt(key: &str, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String> {
    with_open_conn(key, |c| execute_on(c, stmt, max_rows)).map_err(|e| explain(&e.msg))
}

/// 后台脚本 / MCP 单次执行的任务号：与 PG 档同构，一个任务自开一条会话，
/// 跑完即弃（不占用表页 / 目录那条共享句柄，脚本里的提交也不会牵连别人）。
#[derive(Clone)]
pub struct Job {
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn new() -> Self {
        Self { cancel: Arc::new(AtomicBool::new(false)) }
    }
    /// 只置标志：不碰网络，UI 线程直接调用也安全。
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    /// oracle-rs 0.1.7 没有语句级中断（TNS BREAK 没实现），只能在语句之间收手，
    /// 与 SQL Server 档同一口径。
    pub fn interrupt(&self) {
        self.request_stop();
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// MCP / 单语句后台执行：自开一条会话，跑完就丢。
pub fn execute_job(job: &Job, p: &Params, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String> {
    if job.is_cancelled() {
        return Err("查询已取消".to_string());
    }
    let conn = connect(p).map_err(|e| explain(&e.msg))?;
    execute_on(&conn, stmt, max_rows).map_err(|e| explain(&e.msg))
}

/// 常驻事务：与读缓存隔离的一条物理连接。
pub struct OracleTx {
    conn: Arc<Connection>,
    owner: String,
    /// 服务端在语句报错之后把会话整个重置（未提交的这批随之作废）。
    /// 一旦打断，这个事务就再没有能跑语句的连接了。
    dead: bool,
}

impl OracleTx {
    /// 事务另开一条连接（键带 `#tx`），不与表页 / 目录共用句柄：
    /// 同一个连接里表页的 SELECT 会跟着本事务一起提交或回滚。
    pub fn begin(p: &Params, owner: &str) -> R<Self> {
        let conn = connect(p)?;
        let key = format!("{owner}#tx");
        CONNS.lock().unwrap().insert(key.clone(), conn.clone());
        Ok(Self { conn, owner: key, dead: false })
    }
}

impl crate::backend::TxBackend for OracleTx {
    fn execute(&mut self, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String> {
        // 事务内不自动提交，也不刷新提交状态：整批由 commit / rollback 定生死
        let sql = prepare_stmt(stmt);
        if sql.is_empty() {
            return Ok(ExecOutcome { select: None, affected: 0, message: String::new() });
        }
        match exec_stmt(&self.conn, &sql, max_rows, false) {
            Ok(out) => Ok(out),
            Err(e) => {
                // 服务端有时答完 ORA 错误再把会话整个重置：状态已经是 Closed，
                // 错误本身却不带断线标志。每句失败都回查一次，别等下一条才发现问题
                if e.broken || !conn_usable(&self.conn) {
                    self.dead = true;
                    CONNS.lock().unwrap().remove(&self.owner);
                }
                Err(explain(&e.msg))
            }
        }
    }

    fn commit(&mut self) -> Result<(), String> {
        if self.dead {
            return Err("事务连接已被服务端打断，这批改动已经随之回滚，无法提交".to_string());
        }
        match finish_step(&self.conn, true) {
            Ok(()) => {
                CONNS.lock().unwrap().remove(&self.owner);
                Ok(())
            }
            Err(e) => {
                // 提交这步断线：改动到底上去没上去无从确认，按已废处理，
                // 不能再让工具条挂着这条事务（继续 execute 只会得到「已断开」）
                if e.broken || !conn_usable(&self.conn) {
                    self.dead = true;
                }
                CONNS.lock().unwrap().remove(&self.owner);
                Err(explain(&e.msg))
            }
        }
    }

    fn rollback(&mut self) -> Result<(), String> {
        if self.dead {
            // 会话已经没了，服务端自己把事务回滚掉：摘干净句柄就算完成，不用报错
            CONNS.lock().unwrap().remove(&self.owner);
            return Ok(());
        }
        let r = finish_step(&self.conn, false);
        CONNS.lock().unwrap().remove(&self.owner);
        r.map_err(|e| explain(&e.msg))
    }

    fn is_alive(&self) -> bool {
        !self.dead
    }
}

/// 逐条跑脚本。`tx` 在则整批挂在同一个事务里（失败即回滚并停），否则每条各自提交。
pub fn run_script(
    job: &Job,
    p: &Params,
    stmts: &[String],
    max_rows: usize,
    continue_on_error: bool,
    tx: Option<TxHandle>,
) -> (ScriptRun, Option<TxHandle>) {
    let started = Instant::now();
    // 拆句后可能剩下空壳（块尾的 `/`、纯注释行）：这种「语句」不占结果行，
    // 否则脚本跑完表里多出几条什么都没做的记录
    let stmts: Vec<&str> =
        stmts.iter().map(|s| s.as_str()).filter(|s| !prepare_stmt(s).is_empty()).collect();
    let mut runs = Vec::with_capacity(stmts.len());
    let mut cancelled = false;
    let mut open_error = None;
    let mut tx = tx;
    if let Some(handle) = tx.as_mut() {
        // 用户常驻事务：语句全在事务连接上跑，跑完原样还回（仍 open），
        // 提交 / 回滚由工具条上的按钮决定，这里不擅自收尾
        let mut rolled_back = false;
        for stmt in stmts {
            if job.is_cancelled() {
                cancelled = true;
                break;
            }
            let t0 = Instant::now();
            let out = handle.execute(stmt, max_rows);
            let failed = out.is_err();
            runs.push(StmtRun { elapsed_ms: t0.elapsed().as_millis(), result: out });
            if !failed {
                continue;
            }
            // 服务端在语句报错之后把会话整个重置：这批已经被回滚，剩下的语句
            // 没有连接可跑，句柄也不该再留在工具条上（提交只会得到「已断开」）
            rolled_back = !handle.alive();
            if rolled_back || !continue_on_error {
                break;
            }
        }
        if rolled_back {
            drop(tx.take());
        }
        return (
            ScriptRun {
                runs,
                open_error,
                cancelled,
                rolled_back,
                // Oracle 没有 PG 那种「事务进入中止态」的状态机：语句失败要么
                // 会话还在（继续跑），要么整个被打断（这批已回滚），没有 aborted_tx
                aborted_tx: false,
                total_ms: started.elapsed().as_millis(),
            },
            tx,
        );
    }
    // 非事务模式：整批自开一条专属会话跑，不碰表页 / 目录的共享句柄，
    // 否则脚本里的 COMMIT 会把别人正在看的那份未提交内容一起交上去
    let mut conn = match connect(p) {
        Ok(c) => Some(c),
        Err(e) => {
            open_error = Some(e.msg);
            None
        }
    };
    let mut dead_msg: Option<String> = None;
    for stmt in stmts {
        if job.is_cancelled() {
            cancelled = true;
            break;
        }
        let t0 = Instant::now();
        let out = match conn.as_ref() {
            None => Err(dead_msg.take().unwrap_or_else(|| "连接失败，脚本未执行".to_string())),
            Some(c) => {
                let out = execute_on(c, stmt, max_rows).map_err(|e| explain(&e.msg));
                if out.is_err() {
                    // 会话被服务端打断了：非事务档每条各自提交，已跑完的还在库里，
                    // 重登之后接着跑剩下的
                    conn = None;
                    if let Err(e) = connect(p) {
                        dead_msg = Some(format!("重连失败：{}", e.msg));
                    }
                }
                out
            }
        };
        let failed = out.is_err();
        runs.push(StmtRun { elapsed_ms: t0.elapsed().as_millis(), result: out });
        if failed && !continue_on_error {
            break;
        }
    }
    (
        ScriptRun {
            runs,
            open_error,
            cancelled,
            rolled_back: false,
            aborted_tx: false,
            total_ms: started.elapsed().as_millis(),
        },
        None,
    )
}

// ── 写回 ─────────────────────────────────────────────────────────

/// 日期 / 时间戳一律走显式格式模型：直接写 `'2024-01-01'` 会让服务端的
/// `NLS_DATE_FORMAT` 决定能不能解析，换台机器就报错。
pub fn value_expr(meta: &ColMeta, raw: &str) -> R<String> {
    let v = raw.trim();
    if v == NULL_TEXT {
        return Ok("NULL".to_string());
    }
    let ty = meta.ty.to_ascii_uppercase();
    // 网格里 LOB 是预览文本，回写它等于把「<CLOB 12 字符>」当内容存进去
    if v.starts_with("<CLOB ") || v.starts_with("<BLOB ") {
        return Err(format!("列「{}」是大对象，网格里只显示前若干字符，不能在这里改", meta.name).into());
    }
    if !meta.writable {
        return Err(format!("列「{}」（{}）不支持直接写回", meta.name, meta.ty).into());
    }
    if let Some(expr) = date_time_expr(&ty, v) {
        return Ok(expr);
    }
    if ty.starts_with("INTERVAL") {
        // INTERVAL 的文本形态太多（+1 02:03、1-6 …），TO_* 只覆盖其中一种，
        // 这里交给服务端的隐式字符转换（按会话 NLS 格式模型解析）
        return Ok(lit(v));
    }
    if meta.numeric {
        if v.is_empty() {
            return Ok("NULL".to_string());
        }
        v.parse::<f64>().map_err(|_| format!("列「{}」要数值，收到「{v}」", meta.name))?;
        return Ok(v.to_string());
    }
    // 只有 RAW 走十六进制回写：LOB 在元数据层就标成不可写（网格里只有预览），
    // 文本列的值恰好以 0x 开头时必须当字符串写，否则内容被换成解码后的字节
    if ty.starts_with("RAW") {
        let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
        if !hex.is_empty() && !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("列「{}」要十六进制（0x…），收到「{v}」", meta.name).into());
        }
        return Ok(format!("HEXTORAW({})", lit(&hex.to_uppercase())));
    }
    // 去掉网格为「这格本来是字符串」加的引号，与 PG 档同口径
    let body = if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("''", "'")
    } else {
        v.to_string()
    };
    let lit_sql = text_literal(&body);
    Ok(if ty.starts_with("CLOB") || ty.starts_with("NCLOB") {
        format!("TO_CLOB({lit_sql})")
    } else {
        lit_sql
    })
}

/// 网格里的时间可能只写到分（`08:05`），补秒成 `HH24:MI:SS`。
/// 按段补齐，不是补字符——`08:05` 补零会变成 `08:05000`。
fn full_clock(t: &str) -> String {
    let parts: Vec<&str> = t.split(':').collect();
    match parts.len() {
        1 => format!("{}:00:00", parts[0]),
        2 => format!("{}:{}:00", parts[0], parts[1]),
        _ => t.to_string(),
    }
}

/// 日期 / 时间戳列 → 显式格式模型的表达式。认不出形态（或不是日期类列）给 None。
///
/// 格式模型与 `nls_sql` 钉住的那套一致，`T` 分隔的 ISO 串先折成空格：
/// 直接写 `'2024-01-01'` 要让服务端的 `NLS_DATE_FORMAT` 决定能不能解析，换台机器就报错。
/// 带时区的 TIMESTAMP 走 `TO_TIMESTAMP_TZ`，模型补 `TZH:TZM`。
fn date_time_expr(ty_upper: &str, v: &str) -> Option<String> {
    if ty_upper.starts_with("DATE") {
        let text = v.replace('T', " ");
        let (date, time) = text.split_once(' ').unwrap_or((text.as_str(), "00:00:00"));
        let stamp = format!("{date} {}", full_clock(time));
        return Some(format!("TO_DATE({}, 'YYYY-MM-DD HH24:MI:SS')", lit(&stamp)));
    }
    if !ty_upper.starts_with("TIMESTAMP") {
        return None;
    }
    let text = v.replace('T', " ");
    let (date, time) = text.split_once(' ').unwrap_or((text.as_str(), "00:00:00"));
    // 尾部时区（`+08:00` / `Z`）单独摘出来：模型里要不要 TZH:TZM 取决于此
    let (clock, tz) = split_tz(time);
    let (clock, frac) = match clock.split_once('.') {
        Some((c, f)) => (c, f.chars().take(9).collect::<String>()),
        None => (clock, String::new()),
    };
    let mut stamp = format!("{date} {}", full_clock(clock));
    let mut model = String::from("YYYY-MM-DD HH24:MI:SS");
    if !frac.is_empty() {
        stamp.push('.');
        stamp.push_str(&frac);
        model.push_str(&format!(".FF{}", frac.chars().count().clamp(1, 9)));
    }
    if let Some(tz) = tz {
        stamp.push(' ');
        stamp.push_str(&tz);
        model.push_str(" TZH:TZM");
        return Some(format!("TO_TIMESTAMP_TZ({}, '{model}')", lit(&stamp)));
    }
    Some(format!("TO_TIMESTAMP({}, '{model}')", lit(&stamp)))
}

/// `09:13:07.123 +08:00` → (`09:13:07.123`, `+08:00`)；`Z` 当成 UTC。
fn split_tz(time: &str) -> (&str, Option<String>) {
    let t = time.trim();
    if let Some(rest) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        return (rest, Some("+00:00".to_string()));
    }
    // 时区符号只可能出现在第二个冒号之后的 + / - 上
    if let Some(pos) = t.find(['+', '-']).filter(|p| *p > 0) {
        let (clock, zone) = t.split_at(pos);
        let zone = zone.replace(' ', "");
        if zone.matches(':').count() <= 1 && zone.len() <= 6 {
            return (clock.trim_end(), Some(zone));
        }
    }
    (t, None)
}

/// 数据导入的字面量：源文件的一格是纯文本，按目标列类型包成显式表达式。
///
/// 不这么做的话，`'2024-01-01'` 塞进 DATE 列要听服务端的 `NLS_DATE_FORMAT`
/// （多数库默认 `DD-MON-RR`，整批直接 ORA-01861），`'1,234.5'` 塞进 NUMBER 列
/// 同理。格式模型与网格写回（`value_expr`）共用 `date_time_expr` 一套口径。
///
/// 认不出的形态（脏数据 / INTERVAL）原样按字符串给，与改前行为一致：
/// 让服务端的报错说话，而不是驱动自己猜个值把数据灌进去。
pub fn import_cell_literal(type_label: &str, cell: &str) -> String {
    let v = cell.trim();
    if v == NULL_TEXT || v.is_empty() {
        return "NULL".to_string();
    }
    let ty = type_label.to_ascii_uppercase();
    if let Some(expr) = date_time_expr(&ty, v) {
        return expr;
    }
    if ty.starts_with("NUMBER")
        || ty.starts_with("FLOAT")
        || ty.starts_with("BINARY_FLOAT")
        || ty.starts_with("BINARY_DOUBLE")
        || ty.starts_with("INTEGER")
        || ty.starts_with("INT")
        || ty.starts_with("SMALLINT")
        || ty.starts_with("DECIMAL")
        || ty.starts_with("NUMERIC")
        || ty.starts_with("REAL")
    {
        // 能自己解析成数字就不加引号（和网格写回一样），否则交给服务端报错
        if v.parse::<f64>().is_ok() {
            return v.to_string();
        }
        return lit(v);
    }
    if ty.starts_with("RAW") || ty.starts_with("BLOB") {
        let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
        if !hex.is_empty() && hex.len() % 2 == 0 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let expr = format!("HEXTORAW({})", lit(&hex.to_uppercase()));
            return if ty.starts_with("BLOB") { format!("TO_BLOB({expr})") } else { expr };
        }
        return lit(v);
    }
    if ty.starts_with("CLOB") || ty.starts_with("NCLOB") {
        return format!("TO_CLOB({})", text_literal(v));
    }
    lit(v)
}

/// 只执行不提交：写回整批要留在同一个事务里，由最后的 commit / rollback 定生死。
/// `t0` 是这一批的起点：整批共用一条语句预算，不会因逐条各给时限而跑飞。
fn execute_plain(conn: &Arc<Connection>, t0: Instant, sql: &str) -> R<u64> {
    exec_on(conn, t0, sql.to_string(), "写回")
}

/// 把网格工作集写回真库：UPDATE / DELETE 定位条件看行身份口径——
/// 有可靠主键（且不是定长 CHAR 补空格那种）就按主键，否则按 ROWID，
/// 整批一个事务，任何一条失败整体回滚。
///
/// 影响行数 0 视为「这行已经不是当初那行」（别的客户端改过 / 删过），
/// 报错回滚，而不是默默少写一行。
pub fn apply_changes(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    ch: &GridChanges<'_>,
) -> Result<String, String> {
    with_conn(key, p, |conn| {
        let t0 = started();
        // 同义词要落到基表：ALL_TABLES 里没有同义词的行，判视图会误报「已不存在」
        let (base_owner, base_name) = resolve_target(conn, t0, schema, ch.table)?;
        let kind = kind_of(conn, t0, &base_owner, &base_name)?;
        if matches!(kind, TableKind::View) {
            return Err(format!("「{}」是视图 / 物化视图，不能直接编辑；请修改基表", ch.table).into());
        }
        let pk: Vec<&ColMeta> = ch.columns.iter().filter(|c| c.pk).collect();
        // 行身份判定与 select_table 出键用的是同一个函数，两端口径必须一致；
        // ROWID 只对堆表可靠（索引组织表 / 簇表 / 外部表拿不到或会变），故要求 Heap
        let rowid_mode = matches!(kind, TableKind::Heap) && rowid_identity(&ch.columns);
        let want_keys = if rowid_mode { 1 } else { pk.len() };
        if (!ch.updates.is_empty() || !ch.deletes.is_empty()) && want_keys == 0 {
            return Err("该表没有主键，不支持编辑和删除写回".into());
        }
        let target = qualify(db, &base_owner, &base_name);
        let mut touched = 0usize;
        let result: R<usize> = (|| {
            for (key_vals, cells) in ch.updates {
                if key_vals.len() != want_keys {
                    return Err("行标识与当前主键不匹配，请刷新页签".into());
                }
                let mut sets = Vec::with_capacity(cells.len());
                for (col, val) in cells {
                    let Some(meta) = ch.columns.get(*col) else { continue };
                    sets.push(format!("{} = {}", quote_ident(&meta.name), value_expr(meta, val)?));
                }
                if sets.is_empty() {
                    continue;
                }
                let cond = if rowid_mode { where_rowid(key_vals)? } else { where_pk(&pk, key_vals) };
                let sql = format!("UPDATE {target} SET {} WHERE {}", sets.join(", "), cond);
                if execute_plain(conn, t0, &sql)? == 0 {
                    return Err(format!("「{}」里这行已经被别人改过或删掉，整批未写入", ch.table).into());
                }
                touched += 1;
            }
            for key_vals in ch.deletes {
                if key_vals.len() != want_keys {
                    return Err("行标识与当前主键不匹配，请刷新页签".into());
                }
                let cond = if rowid_mode { where_rowid(key_vals)? } else { where_pk(&pk, key_vals) };
                let sql = format!("DELETE FROM {target} WHERE {cond}");
                if execute_plain(conn, t0, &sql)? == 0 {
                    return Err(format!("「{}」里这行已经不存在，整批未写入", ch.table).into());
                }
                touched += 1;
            }
            let idx: Vec<usize> = ch
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.writable)
                .map(|(i, _)| i)
                .collect();
            let names: Vec<String> = idx.iter().filter_map(|i| ch.columns.get(*i)).map(|c| quote_ident(&c.name)).collect();
            for row in ch.inserts {
                let mut vals = Vec::with_capacity(idx.len());
                for &i in &idx {
                    let Some(meta) = ch.columns.get(i) else { continue };
                    vals.push(value_expr(meta, row.get(i).map(String::as_str).unwrap_or(""))?);
                }
                let sql = if names.is_empty() {
                    format!("INSERT INTO {target} DEFAULT VALUES")
                } else {
                    format!("INSERT INTO {target} ({}) VALUES ({})", names.join(", "), vals.join(", "))
                };
                execute_plain(conn, t0, &sql)?;
                touched += 1;
            }
            Ok(touched)
        })();
        match result {
            Ok(n) => {
                finish_step(conn, true)?;
                Ok(format!("已写回 {n} 行"))
            }
            Err(e) => {
                // 回滚失败不能盖掉真正的原因（哪条写不进去）
                if let Err(rb) = finish_step(conn, false) {
                    eprintln!("Oracle 回滚失败：{}", rb.msg);
                }
                Err(e)
            }
        }
    })
    .map_err(|e| explain(&e.msg))
}

/// 主键定位条件：`NULL` 的行要写 `IS NULL`，等值比较永远匹配不上空值。
fn where_pk(pk: &[&ColMeta], vals: &[String]) -> String {
    pk.iter()
        .zip(vals.iter())
        .map(|(c, v)| {
            if v == NULL_TEXT {
                format!("{} IS NULL", quote_ident(&c.name))
            } else {
                match value_expr(c, v) {
                    Ok(expr) => format!("{} = {expr}", quote_ident(&c.name)),
                    Err(_) => format!("{} = {}", quote_ident(&c.name), lit(v)),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// ROWID 行身份条件：网格键格里存的就是回包那列 ROWID 的文本，原样比回去即可。
///
/// 只认合法形状的 ROWID（18 字符 base64）：键值可能被用户手改过、也可能是
/// 上一页留下的脏值，拼进 WHERE 之前先判形态，别把任意字符串送进语句里。
fn where_rowid(vals: &[String]) -> R<String> {
    let raw = vals.first().map(|s| s.trim()).unwrap_or("");
    if raw == NULL_TEXT {
        return Err("这一行没有取到行号（ROWID 为空），请刷新页签后重试".into());
    }
    if !is_rowid_text(raw) {
        return Err("行标识不是合法的 ROWID，请刷新页签后重试".into());
    }
    Ok(format!("ROWID = {}", lit(raw)))
}

// ── 大对象整值读取 ───────────────────────────────────────────────

/// `read_lob*` 的返回：正文 + 服务端报告的总量 + 有没有被上限截掉。
#[derive(Debug, Clone)]
pub struct LobBody {
    /// CLOB / NCLOB 是正文本身；BLOB 是 `0x` 开头的十六进制
    /// （与网格里 RAW / BLOB 预览同一形态，导出层直接当单元格用）
    pub text: String,
    /// 原始字节：BLOB 是内容本身，CLOB 是它的 UTF-8 编码
    pub bytes: Vec<u8>,
    /// 服务端报告的总长（CLOB 按字符、BLOB 按字节）
    pub total: u64,
    /// 正文超过 `limit`，只取了前 `limit`
    pub truncated: bool,
    /// 这一列是不是二进制（BLOB / RAW）
    pub binary: bool,
}

impl LobBody {
    /// 只要文本（网格 / 导出用的单元格内容）。
    pub fn into_text(self) -> String {
        self.text
    }
}

/// 要读的那一格是哪个值：列名 + 行身份。与写回用同一套 `ColMeta` / `RowKey`，
/// 网格现成的选中行直接就能构造。
pub struct CellRef<'a> {
    pub column: &'a str,
    pub key: &'a [String],
    pub columns: &'a [ColMeta],
}

/// 整值读一个 LOB 单元（CLOB / NCLOB / BLOB）：网格单元里只有前
/// `LOB_PREVIEW_CHARS` 个字符，要看全文 / 导出 / 落盘走这条。
///
/// 定位符不在两次调用之间传递（临时 LOB 会被服务端回收，跨页拿来的定位符
/// 更可能是垃圾），所以每次都按行身份重取这一列再分块读——一趟 SELECT
/// 换一次干净定位符，代价可以接受。
///
/// `limit` 为 0 表示用 `LOB_FETCH_LIMIT`。
pub fn read_lob(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    cell: &CellRef<'_>,
    limit: u64,
) -> Result<LobBody, String> {
    with_conn(key, p, |conn| {
        let t0 = started();
        let (owner, name) = resolve_target(conn, t0, schema, table)?;
        let kind = kind_of(conn, t0, &owner, &name)?;
        let cond = identity_cond(conn, t0, kind, cell)?;
        let target = qualify(db, &owner, &name);
        let sql = format!("SELECT {} AS \"DARO$LOB\" FROM {target} WHERE {cond}", quote_ident(cell.column));
        let body = stmt_on(conn, t0, "读取大对象", move |c| async move {
            let res = c.query(&sql, &[]).await?;
            match res.rows.first() {
                // 这一行已经不在了（别人删了 / 键值是旧页留下的）
                None => Ok(None),
                Some(row) => match row.get(0) {
                    Some(v) => Ok(Some(value_lob(&c, v, limit).await?)),
                    None => Ok(None),
                },
            }
        })?;
        body.ok_or_else(|| format!("「{table}.{}」里这一行已经不存在，请刷新", cell.column).into())
    })
    .map_err(|e| explain(&e.msg))
}

/// 同上，只要原始字节（BLOB 落盘 / 下载）。
pub fn read_lob_bytes(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    cell: &CellRef<'_>,
    limit: u64,
) -> Result<Vec<u8>, String> {
    read_lob(key, p, db, schema, table, cell, limit).map(|b| b.bytes)
}

/// 同上，只要十六进制文本（`0x…`）：SQL 转储 / CSV 导出的 BLOB 单元格形态。
pub fn read_lob_hex(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    cell: &CellRef<'_>,
    limit: u64,
) -> Result<String, String> {
    read_lob(key, p, db, schema, table, cell, limit).map(|b| b.text)
}

/// 非 LOB 列的整值读取也走这里（长 VARCHAR2 / RAW 一样按行身份重取）。
pub fn read_cell_text(
    key: &str,
    p: &Params,
    db: &str,
    schema: &str,
    table: &str,
    cell: &CellRef<'_>,
    limit: u64,
) -> Result<String, String> {
    read_lob(key, p, db, schema, table, cell, limit).map(|b| b.text)
}

/// 行身份 → WHERE 条件：与 `apply_changes` 同一套判定（堆表 + ROWID 口径走
/// ROWID，否则按主键逐列），保证读到的就是网格里选中那一行。
fn identity_cond(conn: &Arc<Connection>, t0: Instant, kind: TableKind, cell: &CellRef<'_>) -> R<String> {
    let _ = (conn, t0);
    let rowid_mode = matches!(kind, TableKind::Heap) && rowid_identity(cell.columns);
    if rowid_mode {
        return where_rowid(cell.key);
    }
    let pk: Vec<&ColMeta> = cell.columns.iter().filter(|c| c.pk).collect();
    if pk.is_empty() {
        return Err("这一行既没有可用主键也没有行号，无法定位".into());
    }
    if cell.key.len() != pk.len() {
        return Err("行标识与当前主键不匹配，请刷新页签".into());
    }
    Ok(where_pk(&pk, cell.key))
}

/// 一个值 → 整份 LOB 内容。非 LOB 的列也返回文本，调用方不必先判类型。
async fn value_lob(conn: &Connection, v: &Value, limit: u64) -> std::result::Result<LobBody, Error> {
    match v {
        Value::Null => Ok(LobBody { text: String::new(), bytes: Vec::new(), total: 0, truncated: false, binary: false }),
        Value::Lob(lob) => lob_body(conn, lob, limit).await,
        other => {
            let text = value_scalar(other);
            Ok(LobBody {
                bytes: text.clone().into_bytes(),
                text,
                total: 0,
                truncated: false,
                binary: false,
            })
        }
    }
}

/// LOB → 整份内容：内联的小 LOB 直接用，定位符按 `LOB_CHUNK` 分块取到上限。
async fn lob_body(conn: &Connection, lob: &LobValue, limit: u64) -> std::result::Result<LobBody, Error> {
    let cap = if limit == 0 { LOB_FETCH_LIMIT } else { limit };
    let locator = match lob {
        LobValue::Inline(bytes) => {
            let binary = looks_binary(bytes);
            let n = bytes.len() as u64;
            let keep = (n.min(cap)) as usize;
            let slice = &bytes[..keep];
            return Ok(LobBody {
                text: if binary { hex_text(slice) } else { String::from_utf8_lossy(slice).to_string() },
                bytes: slice.to_vec(),
                total: n,
                truncated: n > cap,
                binary,
            });
        }
        LobValue::Empty | LobValue::Null => {
            return Ok(LobBody { text: String::new(), bytes: Vec::new(), total: 0, truncated: false, binary: lob.is_empty() });
        }
        LobValue::Locator(l) => l.clone(),
    };
    let binary = locator.is_blob() || locator.is_bfile();
    let total = locator.size();
    if total == 0 {
        return Ok(LobBody { text: String::new(), bytes: Vec::new(), total: 0, truncated: false, binary });
    }
    // 单位与 `read_lob_range` 一致：CLOB 按字符、BLOB 按字节
    let want = cap.min(total);
    let mut text = String::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut offset = 1u64;
    let mut got_total = 0u64;
    while got_total < want {
        let amount = LOB_CHUNK.min(want - got_total);
        let chunk = match conn.read_lob_range(&locator, offset, amount).await? {
            LobData::String(s) => {
                let n = s.chars().count() as u64;
                text.push_str(&s);
                n
            }
            LobData::Bytes(b) => {
                let n = b.len() as u64;
                bytes.extend_from_slice(&b);
                n
            }
        };
        // 服务端给不满一块 = 已经到底（或定位符中途失效），按实到量返回
        if chunk == 0 {
            break;
        }
        offset += chunk;
        got_total += chunk;
        if chunk < amount {
            break;
        }
    }
    let truncated = total > got_total;
    if binary {
        let hex = hex_text(&bytes);
        Ok(LobBody { text: hex, bytes, total, truncated, binary: true })
    } else {
        Ok(LobBody { bytes: text.clone().into_bytes(), text, total, truncated, binary: false })
    }
}

// ── 建表语句（DBMS_METADATA）─────────────────────────────────────

/// 模式留空 = 登录用户当前的模式：`GET_DDL` 的第三段名不能是空串，
/// 而界面上的连接节点确实可能没带模式（连的是自己的 schema）。
fn resolve_owner(conn: &Arc<Connection>, t0: Instant, schema: &str) -> R<String> {
    let s = schema.trim();
    if !s.is_empty() {
        return Ok(s.to_string());
    }
    let sql = "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AS S FROM DUAL".to_string();
    let row = query_on(conn, t0, &sql, "目录查询")
        .map(|r| r.rows.first().and_then(|x| x.get(0)).map(value_scalar).unwrap_or_default())?;
    if row.trim().is_empty() {
        return Err("取不到当前登录用户对应的模式名，请在对象名里带上模式".into());
    }
    Ok(row)
}

/// 非表类对象（序列 / 触发器 / 过程 / 包 …）：按 `ALL_OBJECTS` 找归属模式。
/// 给了模式就限定在该模式内找，没限定又撞见同名对象时取自己的那份。
fn dict_object(conn: &Arc<Connection>, t0: Instant, owner: &str, ty: &str, name: &str) -> R<(String, String)> {
    let filter = if owner.trim().is_empty() { String::new() } else { format!("AND OWNER = {}", lit(owner)) };
    let sql = format!(
        "SELECT OWNER, OBJECT_NAME FROM ALL_OBJECTS WHERE OBJECT_NAME = {} AND OBJECT_TYPE = {} {filter} \
         ORDER BY DECODE(OWNER, {}, 0, 1), OWNER",
        lit(name),
        lit(ty),
        lit(owner)
    );
    let found = query_on(conn, t0, &sql, "目录查询").map_err(|e| catalog_err(e, &sql))?;
    match found.rows.first().and_then(|r| match (r.get(0), r.get(1)) {
        (Some(a), Some(b)) => Some((value_scalar(a), value_scalar(b))),
        _ => None,
    }) {
        Some((o, n)) => Ok((o, n)),
        // 文案与旧版判视图那句同形：对象不存在 / 当前用户看不见
        None => Err(format!("「{owner}.{name}」已不存在（结构被改过？请刷新）").into()),
    }
}

/// GET_DDL 的会话级变换参数：不带存储子句、每条语句带分号、含约束。
/// 每次取 DDL 前都重设一遍——参数是会话态，共享句柄上别人可能用过。
fn ddl_transform_sql() -> String {
    let params = [
        ("SQLTERMINATOR", "TRUE"),
        ("SEGMENT_ATTRIBUTES", "FALSE"),
        ("STORAGE", "FALSE"),
        ("TABLESPACE", "FALSE"),
        ("CONSTRAINTS", "TRUE"),
        ("REF_CONSTRAINTS", "TRUE"),
        ("PRETTY", "TRUE"),
    ];
    let body = params
        .iter()
        .map(|(k, v)| format!("  DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, {}, {});", lit(k), v))
        .collect::<Vec<_>>()
        .join("\n");
    format!("BEGIN\n{body}\nEND;")
}

/// 对象的建表 / 建视图语句文本（`DBMS_METADATA.GET_DDL`）。
///
/// 一次调用只做一件事：设参数 → 取正文 →（表）补依赖索引，全在同一份语句预算
/// 里跑完，超时按会话已废处理。`object_type` 用 Oracle 的写法
/// （`TABLE` / `VIEW` / `INDEX` / `SEQUENCE` / `TRIGGER` / `PROCEDURE` …）；
/// 传 `TABLE` 时按字典自动纠正成 `VIEW`（目录里点的可能是视图）。
pub fn object_ddl(
    key: &str,
    p: &Params,
    schema: &str,
    object_type: &str,
    name: &str,
) -> Result<String, String> {
    with_conn(key, p, |conn| {
        let t0 = started();
        let want = object_type.trim().to_ascii_uppercase();
        let (owner, base, ty) = if matches!(want.as_str(), "TABLE" | "VIEW" | "MATERIALIZED VIEW") {
            let (o, b) = resolve_target(conn, t0, &resolve_owner(conn, t0, schema)?, name)?;
            // 物化视图的 DDL 要按 TABLE 取（GET_DDL 里没有 MATERIALIZED VIEW 这一型）
            let real = match kind_of(conn, t0, &o, &b)? {
                TableKind::View => "VIEW",
                _ => "TABLE",
            };
            (o, b, real.to_string())
        } else {
            let hint = resolve_owner(conn, t0, schema)?;
            let (o, b) = dict_object(conn, t0, &hint, &want, name)?;
            (o, b, want)
        };
        plsql_on(conn, t0, ddl_transform_sql(), "设置 DDL 变换参数")?;
        let sql = format!(
            "SELECT DBMS_METADATA.GET_DDL({}, {}, {}) AS \"DARO$DDL\" FROM DUAL",
            lit(&ty),
            lit(&base),
            lit(&owner)
        );
        let mut out = ddl_text(conn, t0, &sql)?;
        if ty == "TABLE" {
            // 独立索引（非约束隐含的那种）GET_DDL 不含，按字典确认有再取，
            // 免得空表也吃一个 ORA-31608
            let cnt = format!(
                "SELECT COUNT(*) AS N FROM ALL_INDEXES WHERE TABLE_OWNER = {} AND TABLE_NAME = {}",
                lit(&owner),
                lit(&base)
            );
            let has = query_on(conn, t0, &cnt, "目录查询").map(|r| r.rows.first().and_then(|row| row.get(0)).map(value_scalar).unwrap_or_default())?;
            if has.trim() != "0" {
                let idx = format!(
                    "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('INDEX', {}, {}) AS \"DARO$DDL\" FROM DUAL",
                    lit(&base),
                    lit(&owner)
                );
                match ddl_text(conn, t0, &idx) {
                    Ok(extra) => {
                        let extra = user_index_ddl(&extra);
                        if !extra.trim().is_empty() {
                            out.push_str("\n\n");
                            out.push_str(&extra);
                        }
                    }
                    // 没有依赖对象 / 权限不够：表结构本身已经拿到，不算失败
                    Err(e) if !e.broken => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(polish_ddl(&out, &format!("{owner}.{base}")))
    })
    .map_err(|e| explain(&e.msg))
}

/// 表 / 视图的建表语句（`object_ddl` 的常用入口，供 SQL 转储调用）。
pub fn table_ddl(key: &str, p: &Params, schema: &str, table: &str) -> Result<String, String> {
    object_ddl(key, p, schema, "TABLE", table)
}

/// 取一段 GET_DDL 的 CLOB 正文（临时定位符，分块读完）。
fn ddl_text(conn: &Arc<Connection>, t0: Instant, sql: &str) -> R<String> {
    let sql = sql.to_string();
    let body = stmt_on(conn, t0, "读取 DDL", move |c| async move {
        let res = c.query(&sql, &[]).await?;
        match res.rows.first().and_then(|r| r.get(0)) {
            None => Ok(LobBody { text: String::new(), bytes: Vec::new(), total: 0, truncated: false, binary: false }),
            Some(v) => value_lob(&c, v, LOB_FETCH_LIMIT).await,
        }
    })?;
    Ok(body.text)
}

/// 只留用户自己建的索引：`GET_DEPENDENT_DDL('INDEX')` 还会回约束隐含索引
/// （`SYS_C…`）和 LOB 段索引（`SYS_IL…$$`），前者在表 DDL 的
/// `PRIMARY KEY … USING INDEX ENABLE` 里已经带上了，后者根本不该手写执行，
/// 原样拼进去再跑一遍必撞重名 / 保留名。
pub fn user_index_ddl(raw: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in raw.replace("\r\n", "\n").replace('\r', "\n").lines() {
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line.trim_end());
        // SQLTERMINATOR 的分号单独成行或跟在行尾：按「这一行以分号结束」切
        if line.trim_end().ends_with(';') {
            blocks.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        blocks.push(cur);
    }
    blocks.into_iter().filter(|b| !system_index(b)).collect::<Vec<_>>().join("\n")
}

/// 这一段是不是系统自己建的索引（名字带 `SYS_` 前缀）。
fn system_index(block: &str) -> bool {
    let flat = block.to_ascii_uppercase().replace('"', "");
    match flat.split_once("INDEX ") {
        None => false,
        Some((head, rest)) => {
            // 只认 CREATE / ALTER 语句里的索引名（`INDEX "OWNER"."NAME"`）
            if !head.trim_end().ends_with("CREATE") && !head.trim_end().ends_with("ALTER") {
                return false;
            }
            let token = rest.split_whitespace().next().unwrap_or("");
            let name = token.split('.').next_back().unwrap_or("").trim_end_matches('(');
            name.starts_with("SYS_")
        }
    }
}

/// GET_DDL 文本的收尾：统一换行、去行尾空白、压缩空行、末尾补分号。
/// 纯函数，单测覆盖。
pub fn polish_ddl(raw: &str, object: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.lines().map(str::trim_end).collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    let mut out: Vec<&str> = Vec::new();
    if let (Some(s), Some(e)) = (first, last) {
        for line in &lines[s..=e] {
            // 连续空行压成一个，单空行留着当语句分隔
            if line.trim().is_empty() && out.last().is_some_and(|p: &&str| p.trim().is_empty()) {
                continue;
            }
            out.push(line);
        }
    }
    let mut text = out.join("\n");
    // 每条语句（以分号结尾）之后留一个空行，方便一段里塞多个对象
    if !text.trim().is_empty() && !text.trim_end().ends_with(';') {
        text.push(';');
    }
    if text.trim().is_empty() {
        eprintln!("Oracle 未取得「{object}」的 DDL（服务端返回空）");
    }
    text
}

// ── 测试 ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_types::RowKey;

    fn meta(name: &str, ty: &str) -> ColMeta {
        let mut m = ColMeta::new(name, ty, numeric_type_text(ty));
        if ty.starts_with("CLOB") || ty.starts_with("BLOB") || ty.starts_with("LONG") {
            m.writable = false;
        }
        m
    }

    #[test]
    fn identifers_and_qualify_follow_oracle_rules() {
        // 双引号内是大小写敏感的；字典回的名字原样加引号即可复用
        assert_eq!(quote_ident("EMP"), "\"EMP\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        // 模式就是用户：两段名，服务名不进表名
        assert_eq!(qualify("FREEPDB1", "SCOTT", "EMP"), "\"SCOTT\".\"EMP\"");
        // 模式留空落到登录用户自己的模式
        assert_eq!(qualify("FREEPDB1", "", "EMP"), "\"EMP\"");
    }

    #[test]
    fn dictionary_literals_are_quoted_and_cannot_escape() {
        // 模式名里带单引号（真建过这种对象）不能把 SQL 拼断
        assert_eq!(lit("O'BRIEN"), "'O''BRIEN'");
    }

    #[test]
    fn long_text_literals_split_under_the_oracle_4000_byte_cap() {
        let big = "字".repeat(1200); // UTF-8 每字 3 字节 → 3600 字节
        let sql = text_literal(&big);
        assert!(sql.contains(" || "), "超长的要拆段：{sql}");
        // 每段都不许顶到 4000 字节上限
        for part in sql.split(" || ") {
            assert!(part.len() <= LITERAL_MAX_BYTES + 2, "段太长：{}", part.len());
        }
        // 拼回来的正文必须一个字不少
        let joined: String = sql.split(" || ").map(|p| p.trim_matches('\'')).collect();
        assert_eq!(joined, big);
        assert_eq!(text_literal(""), "''");
        assert_eq!(text_literal("a'b"), "'a''b'");
    }

    #[test]
    fn paging_sql_uses_offset_fetch_and_caps_rows_only() {
        let cols = vec![meta("EMPNO", "NUMBER(4,0)"), meta("ENAME", "VARCHAR2(10)")];
        let sql = select_table_sql(&cols, "FREE", "SCOTT", "EMP", None, &[], 20, 40);
        assert_eq!(
            sql,
            "SELECT \"EMPNO\", \"ENAME\" FROM \"SCOTT\".\"EMP\" OFFSET 40 ROWS FETCH NEXT 20 ROWS ONLY"
        );
        // 首页偏移必须原样是 0：夹成 1 就白白跳过一行
        assert!(select_table_sql(&[], "f", "s", "T", None, &[], 10, 0).ends_with("OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY"));
        // 行数是前端能传来的野值（0 / 巨大）时要夹进服务端接受的范围
        assert!(select_table_sql(&[], "f", "s", "T", None, &[], 0, 5000).ends_with("OFFSET 5000 ROWS FETCH NEXT 1 ROWS ONLY"));
        assert!(select_table_sql(&[], "f", "s", "T", None, &[], usize::MAX, 0).contains(&format!("FETCH NEXT {QUERY_ROW_LIMIT} ROWS ONLY")));
        // 排序要在 OFFSET 之前，否则分页语义不成立
        let sorted = select_table_sql(
            &[],
            "f",
            "s",
            "T",
            Some("\"ID\" > 10"),
            &[("ID".to_string(), true), ("名字".to_string(), false)],
            5,
            0,
        );
        assert_eq!(
            sorted,
            "SELECT * FROM \"s\".\"T\" WHERE \"ID\" > 10 ORDER BY \"ID\" ASC, \"名字\" DESC OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY"
        );
    }

    #[test]
    fn only_select_and_with_are_reads() {
        assert!(query_is_select("  select 1 from dual"));
        assert!(query_is_select("WITH t AS (SELECT 1 A FROM DUAL) SELECT * FROM t"));
        // 写操作与 PL/SQL 块不能当查询走，否则 affected 行数没处取
        assert!(!query_is_select("INSERT INTO t VALUES (1)"));
        assert!(!query_is_select("BEGIN NULL; END;"));
        assert!(!query_is_select("UPDATE t SET a = 1"));
    }

    #[test]
    fn trailing_semicolons_and_slash_are_stripped() {
        // 走协议发单条语句时尾部带分号会 ORA-00911
        assert_eq!(prepare_stmt("SELECT 1 FROM DUAL;"), "SELECT 1 FROM DUAL");
        assert_eq!(prepare_stmt("SELECT 1 FROM DUAL ;;\n"), "SELECT 1 FROM DUAL");
        assert_eq!(prepare_stmt("BEGIN NULL; END;\n/\n"), "BEGIN NULL; END;");
        // 块内部的分号一个都不能动
        assert_eq!(prepare_stmt("BEGIN a; b; END;"), "BEGIN a; b; END;");
        // 带 PL/SQL 体的 DDL 同样要留下收尾分号，否则服务端当块没写完
        assert_eq!(
            prepare_stmt("CREATE PROCEDURE DARO.P1 (P IN OUT NUMBER) IS BEGIN P := P + 1; END;"),
            "CREATE PROCEDURE DARO.P1 (P IN OUT NUMBER) IS BEGIN P := P + 1; END;"
        );
        assert_eq!(prepare_stmt("CREATE TRIGGER T1 BEFORE INSERT ON T BEGIN NULL; END trigger1;"),
            "CREATE TRIGGER T1 BEFORE INSERT ON T BEGIN NULL; END trigger1;");
        // 普通 DDL 与文本里出现的 END 都不算块收尾
        assert_eq!(prepare_stmt("CREATE TABLE T (A NUMBER);"), "CREATE TABLE T (A NUMBER)");
        assert_eq!(prepare_stmt("DROP TABLE T;"), "DROP TABLE T");
        assert_eq!(prepare_stmt("INSERT INTO T (S) VALUES ('the end');"), "INSERT INTO T (S) VALUES ('the end')");
        assert_eq!(prepare_stmt("SELECT * FROM FRIEND;"), "SELECT * FROM FRIEND");
    }

    #[test]
    fn type_text_keeps_precision_and_marks_numeric() {
        assert_eq!(column_type_text("VARCHAR2", None, None, 20), "VARCHAR2(20)");
        assert_eq!(column_type_text("NUMBER", Some(10), Some(2), 22), "NUMBER(10,2)");
        // DATA_PRECISION 为空 = 浮点型 NUMBER，不能瞎补 (0,0)
        assert_eq!(column_type_text("NUMBER", None, None, 22), "NUMBER");
        assert_eq!(column_type_text("TIMESTAMP(6)", None, Some(6), 11), "TIMESTAMP(6)");
        assert_eq!(column_type_text("NVARCHAR2", None, None, 40), "NVARCHAR2(40)");
        assert!(numeric_type_text("NUMBER(10,2)"));
        assert!(numeric_type_text("FLOAT"));
        assert!(!numeric_type_text("VARCHAR2(20)"));
        // 大对象与 LONG 在网格里改不了（要整段重写），标成只读
        assert!(!meta("DOC", "CLOB").writable);
        assert!(!meta("PIC", "BLOB").writable);
        assert!(meta("ENAME", "VARCHAR2(10)").writable);
    }

    #[test]
    fn value_text_follows_the_grid_conventions() {
        assert_eq!(float_text(1.0), "1");
        assert_eq!(float_text(-2.5), "-2.5");
        assert_eq!(float_text(1e300), "1e300");
        assert_eq!(hex_text(&[0x00, 0xAB, 0xFF]), "0x00ABFF");
        let d = OracleDate::new(2026, 11, 29, 0, 0, 0);
        // Oracle 的 DATE 带时间，整天 0 点也要补全，不能只给日期
        assert_eq!(fmt_date(&d), "2026-11-29 00:00:00");
        let t = OracleTimestamp::new(2026, 11, 29, 8, 5, 3, 100_000);
        assert_eq!(fmt_timestamp(&t), "2026-11-29 08:05:03.1");
        let whole = OracleTimestamp::new(2026, 1, 2, 3, 4, 5, 0);
        assert_eq!(fmt_timestamp(&whole), "2026-01-02 03:04:05");
    }

    #[test]
    fn write_values_use_explicit_format_models_and_typed_wrappers() {
        // 日期不能裸写字面量：能不能解析取决于服务端的 NLS_DATE_FORMAT
        assert_eq!(
            value_expr(&meta("HIRE", "DATE"), "2026-11-29 08:05:03").unwrap(),
            "TO_DATE('2026-11-29 08:05:03', 'YYYY-MM-DD HH24:MI:SS')"
        );
        assert_eq!(
            value_expr(&meta("HIRE", "DATE"), "2026-11-29").unwrap(),
            "TO_DATE('2026-11-29 00:00:00', 'YYYY-MM-DD HH24:MI:SS')"
        );
        assert_eq!(
            value_expr(&meta("AT", "TIMESTAMP(6)"), "2026-11-29 08:05:03.25").unwrap(),
            "TO_TIMESTAMP('2026-11-29 08:05:03.25', 'YYYY-MM-DD HH24:MI:SS.FF2')"
        );
        // NULL 与数值空串
        assert_eq!(value_expr(&meta("ID", "NUMBER"), NULL_TEXT).unwrap(), "NULL");
        assert_eq!(value_expr(&meta("ID", "NUMBER"), "  12 ").unwrap(), "12");
        assert_eq!(value_expr(&meta("ID", "NUMBER"), "").unwrap(), "NULL");
        // 文本里带单引号要双写
        assert_eq!(value_expr(&meta("N", "VARCHAR2(10)"), "O'Brien").unwrap(), "'O''Brien'");
        // 十六进制 → RAW
        assert_eq!(value_expr(&meta("R", "RAW(16)"), "0x00AB").unwrap(), "HEXTORAW('00AB')");
        // LOB 在元数据层就标了不可写，写回要挡下（网格只有预览文本）
        let e = value_expr(&meta("B", "BLOB"), "0xFF").unwrap_err();
        assert!(e.msg.contains("不支持直接写回"), "{e}");
        // 文本列恰好以 0x 开头：按字符串写，不能解码成字节
        assert_eq!(value_expr(&meta("TAG", "VARCHAR2(20)"), "0x1A").unwrap(), "'0x1A'");
    }

    #[test]
    fn unroundtrippable_cells_are_refused_not_silently_written() {
        // 数值列收到文本要挡住，否则整批写完才在服务端报 ORA-01722
        let e = value_expr(&meta("ID", "NUMBER(10)"), "abc").unwrap_err();
        assert!(e.msg.contains("要数值"), "{e}");
        // 大对象列网格里只有预览文本，写回等于用占位符覆盖正文
        let e = value_expr(&meta("DOC", "VARCHAR2(50)"), "<CLOB 9000 字符>").unwrap_err();
        assert!(e.msg.contains("大对象"), "{e}");
        // 只读列（LONG / LOB）不参与写回
        let e = value_expr(&meta("L", "LONG"), "x").unwrap_err();
        assert!(e.msg.contains("不支持直接写回"), "{e}");
    }

    #[test]
    fn pk_predicate_writes_is_null_for_null_keys() {
        let cols = vec![meta("ID", "NUMBER"), meta("SITE", "VARCHAR2(10)")];
        let pk: Vec<&ColMeta> = cols.iter().collect();
        // 主键值本身是 NULL 时，`COL = NULL` 永远不成立，必须 IS NULL
        assert_eq!(
            where_pk(&pk, &["1".to_string(), NULL_TEXT.to_string()]),
            "\"ID\" = 1 AND \"SITE\" IS NULL"
        );
        assert_eq!(where_pk(&pk, &["1".to_string(), "x".to_string()]), "\"ID\" = 1 AND \"SITE\" = 'x'");
    }

    #[test]
    fn connection_config_maps_the_form_fields() {
        let p = Params {
            host: "db01.corp".into(),
            port: 0,
            user: " scott ".into(),
            password: "tiger".into(),
            service: "FREEPDB1".into(),
            sid: false,
        };
        let (host, port) = host_port(&p).unwrap();
        assert_eq!((host.as_str(), port), ("db01.corp", 1521));
        // 端口留空兜 1521，用户名两边空格要去掉
        let cfg = config(&p).expect("该组得出配置");
        assert_eq!(cfg.username, "scott");
        assert_eq!(cfg.port, 1521);
        assert_eq!(cfg.service.service_name(), Some("FREEPDB1"));
        // SID 与服务名是两种连接法：勾了 SID 就不能还按服务名敲门
        let sid = Params { sid: true, service: "ORCL".into(), ..p.clone() };
        let cfg = config(&sid).unwrap();
        assert_eq!(cfg.service.sid(), Some("ORCL"));
    }

    #[test]
    fn unsupportable_host_forms_are_rejected_before_connecting() {
        // TNS 描述符 / host/实例 这两种写法驱动认不了，要早说，别去敲门
        let base = Params {
            host: String::new(),
            port: 1521,
            user: "scott".into(),
            password: "t".into(),
            service: "FREE".into(),
            sid: false,
        };
        assert!(host_port(&base).unwrap_err().msg.contains("不能为空"));
        let tns = Params { host: "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)))".into(), ..base.clone() };
        assert!(host_port(&tns).unwrap_err().msg.contains("TNS"));
        let inst = Params { host: "db01/ORCL".into(), ..base.clone() };
        assert!(host_port(&inst).unwrap_err().msg.contains("初始数据库"));
        let nosvc = Params { host: "db01".into(), service: " ".into(), ..base.clone() };
        assert!(config(&nosvc).unwrap_err().msg.contains("服务名"));
        let nouser = Params { host: "db01".into(), user: "".into(), ..base };
        assert!(config(&nouser).unwrap_err().msg.contains("用户名"));
    }

    #[test]
    fn driver_errors_keep_the_ora_number_and_explain_the_common_ones() {
        let e = Error::oracle(942, "table or view not exist");
        let msg = db_err(&e);
        assert_eq!(msg, "ORA-00942: table or view not exist");
        // 编号补零到五位，且 ORA-00942 不能只翻译一半
        assert_eq!(ora_code(&msg), Some(942));
        assert!(explain(&msg).contains("权限"), "{}", explain(&msg));
        assert!(explain("ORA-00001: unique constraint violated").contains("唯一"));
        // 没编号的报错原样给出去，不要瞎加解释
        assert_eq!(explain("connection closed unexpectedly"), "connection closed unexpectedly");
        // 重定向 / 校验器这类「驱动能力边界」要说清下一步做什么
        let r = db_err(&Error::ConnectionRedirect("scan01".into()));
        assert!(r.contains("SCAN") && r.contains("节点"), "{r}");
        let v = db_err(&Error::UnsupportedVerifierType(0x105));
        assert!(v.contains("校验器"), "{v}");
    }

    #[test]
    fn connection_death_is_classified_by_error_kind_not_by_text() {
        // ORA 报错是服务端答了但语句不行，连接还好着——摘掉句柄会让人白重连
        let srv = Fail::from(Error::oracle(942, "no such table"));
        assert!(!srv.broken);
        let dead = Fail::from(Error::ConnectionClosed);
        assert!(dead.broken);
        let io = Fail::from(Error::Io(std::io::Error::other("boom")));
        assert!(io.broken);
        let refused = Fail::from(Error::ConnectionRefused { error_code: None, message: None });
        assert!(refused.broken, "连不上就按死连接摘掉，宁可白重连也不留脏句柄");
        // 监听器答了「没有这个服务」是配置不对，不是会话断了
        let bad_svc = Fail::from(Error::InvalidServiceName {
            service_name: Some("ORCL".into()),
            message: None,
        });
        assert!(!bad_svc.broken, "服务名写错不该被当成断线");
        // oracle-rs 把 ConnectionNotReady 排除在 is_connection_error 之外，可句柄确实废了：
        // 不摘掉的话之后每条语句都卡在 "connection not ready"
        assert!(Fail::from(Error::ConnectionNotReady).broken);
        // 重置协议拿不到 ORA 文本时（0.1.7 在 Oracle Free 上就是如此），要把
        // 「会话已断、下一条会重连」讲清楚，不能把驱动的英文原话丢给用户
        let lost = Fail::from(Error::ConnectionClosedByServer(
            "Query failed - Oracle closed the connection without providing error details. \
             This typically indicates insufficient privileges or the object doesn't exist."
                .into(),
        ));
        assert!(lost.broken, "{lost:?}");
        assert!(
            lost.msg.contains("重新登录") && !lost.msg.contains("without providing"),
            "{}",
            lost.msg
        );
    }

    #[test]
    fn closed_handle_is_reported_not_reconnected_silently() {
        // 单测之间共用注册表，这里用独占键名（见 feedback-daro-test-isolation）
        let key = "oracle-unit-closed";
        close(key);
        let e = execute_stmt(key, "SELECT 1 FROM DUAL", 10).unwrap_err();
        assert!(e.contains("已关闭"), "{e}");
    }

    // ── 真机用例 ──────────────────────────────────────────────────
    //
    // 夹具是本机 Oracle Free 容器（`docker.1ms.run/gvenzl/oracle-free:23-slim`，
    // 口令在 .scratch/oracle-test.env，端口 1521）。不可达时直接 skip，
    // 别把「没起容器」报成驱动的错。
    //
    // cargo test --lib oracle -- --ignored --nocapture

    fn oracle_server() -> Option<Params> {
        let p = Params {
            host: std::env::var("DARO_ORACLE_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: std::env::var("DARO_ORACLE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1521),
            user: std::env::var("DARO_ORACLE_USER").unwrap_or_else(|_| "daro".into()),
            password: std::env::var("DARO_ORACLE_PASSWORD").unwrap_or_else(|_| "DaroApp88".into()),
            service: std::env::var("DARO_ORACLE_SERVICE").unwrap_or_else(|_| "FREEPDB1".into()),
            sid: false,
        };
        match probe(&p) {
            Ok(()) => Some(p),
            Err(e) => {
                eprintln!("[oracle] skip：夹具不可达（{}）", e.msg);
                None
            }
        }
    }

    /// 每个用例独占一套对象名（表 / 视图 / 序列 / 同义词 / 过程各一）与独占
    /// 连接键：Oracle 的对象全落在登录用户自己的模式里，名字不隔开就互踩。
    /// 返回 (连接键, 参数, 模式名, 表名)。
    fn oracle_fixture(tag: &str) -> Option<(String, Params, String, String)> {
        let p = oracle_server()?;
        let schema = p.user.to_uppercase();
        // 不带引号的标识符在服务端一律折成大写，对象名要按这个形态比
        let tab = format!("DARO_IT_{}", tag.to_uppercase());
        let key = format!("oracle-真机-{tag}");
        close(&key);
        ensure(&key, &p).expect("夹具连不上");
        let drop_all = |kind: &str, suffix: &str| {
            format!("DROP {kind} IF EXISTS {schema}.{tab}{suffix}")
        };
        for stmt in [
            drop_all("SYNONYM", "_SYN"),
            drop_all("VIEW", "_V"),
            drop_all("PROCEDURE", "_P"),
            drop_all("TABLE", ""),
            drop_all("SEQUENCE", "_SEQ"),
            format!(
                "CREATE TABLE {schema}.{tab} ( \
                 EMPNO NUMBER(6) PRIMARY KEY, ENAME VARCHAR2(30), SAL NUMBER(10,2), \
                 HIRED DATE, DOC CLOB, PIC RAW(8))"
            ),
            format!("CREATE INDEX {tab}_IX ON {schema}.{tab} (ENAME)"),
            format!("CREATE VIEW {schema}.{tab}_V AS SELECT EMPNO, ENAME FROM {schema}.{tab}"),
            format!("CREATE SEQUENCE {schema}.{tab}_SEQ START WITH 100 INCREMENT BY 1"),
            format!("CREATE SYNONYM {schema}.{tab}_SYN FOR {schema}.{tab}"),
            format!("CREATE PROCEDURE {schema}.{tab}_P (P_N IN OUT NUMBER) IS BEGIN P_N := P_N + 1; END;"),
        ] {
            execute_stmt(&key, &stmt, 0).unwrap_or_else(|e| panic!("夹具建对象失败：{e}\n{stmt}"));
        }
        Some((key, p, schema, tab))
    }

    fn oracle_teardown(key: &str, schema: &str, tab: &str) {
        for stmt in [
            format!("DROP SYNONYM {schema}.{tab}_SYN"),
            format!("DROP VIEW {schema}.{tab}_V"),
            format!("DROP PROCEDURE {schema}.{tab}_P"),
            format!("DROP SEQUENCE {schema}.{tab}_SEQ"),
            format!("DROP TABLE {schema}.{tab} CASCADE CONSTRAINTS PURGE"),
        ] {
            let _ = execute_stmt(key, &stmt, 0);
        }
        close(key);
    }

    /// 拿真连接跑一段只读逻辑，失败直接 panic（夹具的错不该算进断言）。
    fn fixture_on<T>(key: &str, p: &Params, f: impl FnOnce(&Arc<Connection>) -> R<T>) -> T {
        with_conn(key, p, f).unwrap_or_else(|e| panic!("夹具调用失败：{}", e.msg))
    }

    /// 界面上没有「序列 / 同义词」这两类节点（Navicat 的 Oracle 树也没有），
    /// 但夹具建了这两类对象，测试要确认字典查询按属主过滤后真能取到它们
    /// ——同义词解析（`resolve_target`）依赖的就是同一批字典视图。
    fn list_sequences(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
        catalog(
            conn,
            &format!(
                "SELECT SEQUENCE_NAME FROM ALL_SEQUENCES WHERE SEQUENCE_OWNER = {} ORDER BY SEQUENCE_NAME",
                lit(schema)
            ),
        )
    }

    fn list_synonyms(conn: &Arc<Connection>, schema: &str) -> R<Vec<String>> {
        catalog(
            conn,
            &format!(
                "SELECT SYNONYM_NAME FROM ALL_SYNONYMS WHERE OWNER = {} ORDER BY SYNONYM_NAME",
                lit(schema)
            ),
        )
    }

    /// 目录树六类节点 + 列形 + 表部件：全部要拿到字典里真有的行，
    /// 且独立索引不许和约束索引混在一起。
    #[test]
    #[ignore = "打本机 Oracle 容器，需要服务可达"]
    fn catalog_returns_what_the_dictionary_has() {
        let Some((key, p, schema, tab)) = oracle_fixture("catalog") else { return };
        let (dbs, schemas) = fixture_on(&key, &p, |c| {
            Ok((try_list_databases(c)?, try_list_schemas(c)?))
        });
        assert_eq!(dbs, vec![p.service.to_uppercase()], "「数据库」节点就是服务名");
        assert!(schemas.contains(&schema), "模式=用户，登录者自己必须在清单里");

        let (tables, views, seqs, syns, routines) = fixture_on(&key, &p, |c| {
            Ok((
                try_list_tables(c, &schema)?,
                try_list_views(c, &schema)?,
                list_sequences(c, &schema)?,
                list_synonyms(c, &schema)?,
                try_list_routines(c, &schema)?,
            ))
        });
        assert!(tables.iter().any(|t| t == &tab), "表清单里要有夹具表：{tables:?}");
        assert!(views.iter().any(|v| v == &format!("{tab}_V")));
        assert!(seqs.iter().any(|s| s == &format!("{tab}_SEQ")));
        assert!(syns.iter().any(|s| s == &format!("{tab}_SYN")));
        assert!(routines.iter().any(|r| r == &format!("{tab}_P")), "过程清单：{routines:?}");
        // 系统用户的表不能混进来自《我的模式》
        assert!(!tables.iter().any(|t| t.starts_with("CDB_")), "只列当前用户自己的对象");

        let cols = fixture_on(&key, &p, |c| try_table_columns(c, &schema, &tab));
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["EMPNO", "ENAME", "SAL", "HIRED", "DOC", "PIC"]);
        assert!(cols[0].pk, "主键列要标出来，网格才有行身份");
        assert!(!cols[1].pk);
        assert!(cols[0].numeric && cols[2].numeric, "NUMBER 走右对齐数值列");
        assert!(!cols[1].numeric && !cols[3].numeric);
        assert_eq!(cols[2].ty, "NUMBER(10,2)", "精度/标度要照字典回原样拼");
        assert_eq!(cols[1].ty, "VARCHAR2(30)");
        assert!(!cols[4].writable, "CLOB 只有预览文本，标成只读");
        assert!(cols[5].writable && cols[5].ty.starts_with("RAW"));

        let (idx, fks, uniq, checks, trg) =
            fixture_on(&key, &p, |c| try_table_parts(c, &schema, &tab));
        assert_eq!(idx, vec![format!("{tab}_IX")], "独立索引单独成组：{idx:?}");
        assert!(fks.is_empty() && uniq.is_empty() && checks.is_empty() && trg.is_empty(),
            "夹具没建这些，不该凭空多出：{fks:?} {uniq:?} {checks:?} {trg:?}");

        let by_table = fixture_on(&key, &p, |c| Ok(all_columns_by_table(c, &schema)));
        assert!(by_table.iter().any(|(t, cs)| t == &tab && cs.len() == 6));

        // 目录里没有的表要报错，不能回一份空列清单让设计器画成「无字段」
        let e = on_err(&key, &p, |c| try_table_columns(c, &schema, "DARO_IT_NOT_THERE"));
        assert!(e.contains("目录里找不到") && e.contains("权限"), "{e}");
        oracle_teardown(&key, &schema, &tab);
    }

    /// 夹具之外的失败路径：拿 `Err` 而不是 panic。
    fn on_err<T>(key: &str, p: &Params, f: impl FnOnce(&Arc<Connection>) -> R<T>) -> String {
        with_conn(key, p, f).err().map(|e| e.msg).expect("该报错却没报错")
    }

    /// 取数一条链：筛选 / 排序下推、翻页、计数、NULL / 中文 / LOB 预览 / RAW 十六进制。
    #[test]
    #[ignore = "打本机 Oracle 容器，需要服务可达"]
    fn grid_pages_filters_and_renders_values() {
        let Some((key, p, schema, tab)) = oracle_fixture("grid") else { return };
        // 正文要超过 LOB 预览上限（2000 字符）才测得出「只读一截」，可 Oracle 的
        // 字符字面量硬上限 4000 字节——所以分两段 TO_CLOB 再拼
        execute_stmt(
            &key,
            &format!(
                "INSERT INTO {schema}.{tab} (EMPNO, ENAME, SAL, HIRED, DOC, PIC) VALUES \
                 (1, '张三', 1500.50, TO_DATE('2024-01-02 08:05:03','YYYY-MM-DD HH24:MI:SS'), \
                  TO_CLOB(RPAD('x', 2000, 'x')) || TO_CLOB(RPAD('字', 1000, '文')), HEXTORAW('00AB'))"
            ),
            0,
        )
        .expect("夹具写行失败");
        execute_stmt(&key, &format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (2, '李四')"), 0)
            .expect("夹具写行失败");
        // 第 3 行放一段没到预览上限的多字节正文，验证 LOB 读回来的不是乱码
        execute_stmt(
            &key,
            &format!(
                "INSERT INTO {schema}.{tab} (EMPNO, ENAME, DOC) VALUES (3, '王五', TO_CLOB('多字节正文·测试'))"
            ),
            0,
        )
        .expect("夹具写行失败");

        let page =
            select_table(&key, &p, &p.service, &schema, &tab, None, &[("EMPNO".into(), true)], 0, 2)
                .unwrap();
        assert_eq!(page.rows.len(), 2);
        assert!(page.truncated, "还有第 3 行就要标截断");
        assert_eq!(page.rows[0][0], "1");
        assert_eq!(page.rows[0][1], "张三", "UTF-8 正文不能变成转义");
        assert_eq!(page.keys[0], vec!["1".to_string()], "行身份取主键格");
        // DATE 永远带时间；没写日期的行按 NULL 打字面
        assert_eq!(page.rows[0][3], "2024-01-02 08:05:03");
        assert_eq!(page.rows[1][3], NULL_TEXT);
        // CLOB 只读前 LOB_PREVIEW_CHARS 个字符，剩下的标总量；RAW 走 0x 十六进制。
        // 总长不写死：RPAD 的第二参按字节算，多字节填充字在不同字符集下个数不同
        let doc = &page.rows[0][4];
        assert!(doc.starts_with("xxxx"), "LOB 预览要真取回正文：{}", doc.chars().take(24).collect::<String>());
        assert!(!doc.starts_with("<CLOB "), "预览上限之内不该退化成占位符");
        let split = doc.char_indices().nth(LOB_PREVIEW_CHARS as usize).expect("预览要填满上限").0;
        let (body, tail) = doc.split_at(split);
        assert_eq!(body.chars().count(), LOB_PREVIEW_CHARS as usize, "只取上限个字符");
        let total: usize = tail
            .strip_prefix("…(共 ")
            .and_then(|s| s.strip_suffix(" 字符)"))
            .unwrap_or_else(|| panic!("超出上限要标总量：{tail}"))
            .parse()
            .expect("总量要写成数字");
        assert!(total > LOB_PREVIEW_CHARS as usize, "夹具正文要长过预览上限才测得出截断：{total}");
        assert_eq!(page.rows[1][4], NULL_TEXT);
        assert_eq!(page.rows[0][5], "0x00AB");
        // 标度非零的 NUMBER 不能把 1500.50 显示成 1500.5 之外的怪样子
        assert!(page.rows[0][2].starts_with("1500.5"), "{}", page.rows[0][2]);

        let next =
            select_table(&key, &p, &p.service, &schema, &tab, None, &[("EMPNO".into(), true)], 2, 2)
                .unwrap();
        assert_eq!(next.rows.len(), 1);
        assert_eq!(next.rows[0][0], "3", "OFFSET 夹成 ≥1 就会漏掉第一行");
        assert_eq!(next.rows[0][4], "多字节正文·测试", "没到上限的 CLOB 整段取回，不加截断标记");

        let sorted = select_table(
            &key,
            &p,
            &p.service,
            &schema,
            &tab,
            Some("SAL IS NOT NULL"),
            &[("SAL".to_string(), false)],
            0,
            10,
        )
        .unwrap();
        assert_eq!(sorted.rows.len(), 1);
        assert_eq!(sorted.rows[0][0], "1");

        assert_eq!(count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(), 3);
        assert_eq!(
            count_table(&key, &p, &p.service, &schema, &tab, Some("SAL IS NULL")).unwrap(),
            2
        );
        // 同义词指向的也是同一张表
        let via_syn = select_table(
            &key,
            &p,
            &p.service,
            &schema,
            &format!("{tab}_SYN"),
            None,
            &[("EMPNO".into(), true)],
            0,
            10,
        )
        .unwrap();
        assert_eq!(via_syn.rows.len(), 3);
        oracle_teardown(&key, &schema, &tab);
    }

    /// 网格写回：增 / 改 / 删一起提交，行被别人动过要整批不写。
    #[test]
    #[ignore = "打本机 Oracle 容器，需要服务可达"]
    fn write_back_applies_and_refuses_stale_rows() {
        let Some((key, p, schema, tab)) = oracle_fixture("write") else { return };
        let cols = fixture_on(&key, &p, |c| try_table_columns(c, &schema, &tab));
        // 整行形态（列序同 cols）：主键 10 与下面被改的 9 隔开，否则插入撞主键
        let full = |v: &str| vec![
            "10".to_string(),
            format!("'{v}'"),
            "100.25".to_string(),
            "2025-03-04 05:06:07".to_string(),
            NULL_TEXT.to_string(),
            "0x01".to_string(),
        ];
        execute_stmt(&key, &format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (9, 'init')"), 0)
            .expect("夹具写行失败");

        let upd: Vec<(RowKey, Vec<(usize, String)>)> =
            vec![(vec!["9".to_string()], vec![(1, "'改过了'".to_string()), (2, "888.5".to_string())])];
        let ch = GridChanges {
            table: &tab,
            columns: &cols,
            updates: &upd,
            deletes: &[],
            inserts: &[full("新增的")],
        };
        let msg = apply_changes(&key, &p, &p.service, &schema, &ch).unwrap();
        assert_eq!(msg, "已写回 2 行", "回执要说清写了几行：{msg}");
        let page = select_table(&key, &p, &p.service, &schema, &tab, None, &[("EMPNO".into(), true)], 0, 10)
            .unwrap();
        let row9 = page.rows.iter().find(|r| r[0] == "9").expect("改完要还在");
        assert_eq!(row9[1], "改过了");
        assert_eq!(row9[2], "888.5");
        let row10 = page.rows.iter().find(|r| r[0] == "10").expect("新增行要落库");
        assert_eq!(row10[1], "新增的");
        // 数值 / 日期 / RAW 都按类型落库，不是落成字符串
        assert_eq!(row10[2], "100.25");
        assert_eq!(row10[3], "2025-03-04 05:06:07");
        assert_eq!(row10[5], "0x01");
        // 只读列（CLOB 预览）不进 INSERT 的列清单
        assert_eq!(row10[4], NULL_TEXT);

        // 行身份对不上（别人删过了）→ 整批不写
        let stale: Vec<(RowKey, Vec<(usize, String)>)> =
            vec![(vec!["4242".to_string()], vec![(1, "'没人'".to_string())])];
        let ch = GridChanges {
            table: &tab,
            columns: &cols,
            updates: &stale,
            deletes: &[],
            inserts: &[],
        };
        let e = apply_changes(&key, &p, &p.service, &schema, &ch).unwrap_err();
        assert!(e.contains("已经被别人改过或删掉"), "{e}");
        let still = select_table(&key, &p, &p.service, &schema, &tab, None, &[], 0, 10).unwrap();
        assert_eq!(still.rows.len(), 2, "失败的批次不能留下半条写入");

        // 删除按主键定位
        let ch = GridChanges {
            table: &tab,
            columns: &cols,
            updates: &[],
            deletes: &[vec!["9".to_string()]],
            inserts: &[],
        };
        apply_changes(&key, &p, &p.service, &schema, &ch).unwrap();
        let left = select_table(&key, &p, &p.service, &schema, &tab, None, &[], 0, 10).unwrap();
        assert_eq!(left.rows.len(), 1);
        assert_eq!(left.rows[0][1], "新增的");

        // 视图不可编辑：报的是「去找基表」，不是悄悄写进去
        let vcols = fixture_on(&key, &p, |c| try_table_columns(c, &schema, &format!("{tab}_V")));
        let ch = GridChanges {
            table: &format!("{tab}_V"),
            columns: &vcols,
            updates: &[(vec!["9".to_string()], vec![(1, "'x'".to_string())])],
            deletes: &[],
            inserts: &[],
        };
        let e = apply_changes(&key, &p, &p.service, &schema, &ch).unwrap_err();
        assert!(e.contains("视图"), "{e}");
        oracle_teardown(&key, &schema, &tab);
    }

    /// 脚本与事务：非事务档每条各自提交；常驻事务里回滚要真的丢掉，提交要留住。
    #[test]
    #[ignore = "打本机 Oracle 容器，需要服务可达"]
    fn script_and_tx_follow_commit_semantics() {
        let Some((key, p, schema, tab)) = oracle_fixture("script") else { return };
        let job = Job::new();
        let stmts: Vec<String> = vec![
            format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (11, '甲')"),
            format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (12, '乙')"),
        ];
        let (run, _) = run_script(&job, &p, &stmts, 100, false, None);
        assert!(run.open_error.is_none(), "{:?}", run.open_error);
        assert!(run.runs.iter().all(|r| r.result.is_ok()), "{:?}", run.runs.iter().map(|r| r.result.as_ref().err()).collect::<Vec<_>>());
        assert!(!run.rolled_back && !run.aborted_tx && !run.cancelled);
        assert_eq!(count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(), 2, "脚本跑完就该在库里");

        // 第三条撞主键：勾「继续」也要停在第二条之后能验的地方
        let bad = vec![
            format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (13, '丙')"),
            format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (11, '重复')"),
            format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (14, '丁')"),
        ];
        let (run, _) = run_script(&job, &p, &bad, 100, false, None);
        assert_eq!(run.runs.len(), 2, "第一条失败后不许接着跑");
        assert!(run.runs[1].result.is_err());
        assert_eq!(
            count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(),
            3,
            "失败前那条已提交的行不该被牵连"
        );

        // 常驻事务：回滚丢掉，提交留住
        let tx = TxHandle::new(Box::new(OracleTx::begin(&p, "oracle-真机-script").unwrap()));
        let (run, tx) = run_script(
            &job,
            &p,
            &[format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (21, '事务里的')")],
            100,
            false,
            Some(tx),
        );
        assert!(run.runs.iter().all(|r| r.result.is_ok()));
        assert!(!run.rolled_back, "事务句柄原样还回，不擅自收尾");
        let tx = tx.unwrap();
        tx.rollback().unwrap();
        assert_eq!(count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(), 3, "回滚掉的不能留在库里");

        let tx = TxHandle::new(Box::new(OracleTx::begin(&p, "oracle-真机-script").unwrap()));
        let (run, tx) = run_script(
            &job,
            &p,
            &[format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (22, '留住的')")],
            100,
            false,
            Some(tx),
        );
        assert!(run.runs.iter().all(|r| r.result.is_ok()));
        tx.unwrap().commit().unwrap();
        assert_eq!(count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(), 4);

        // 事务里语句失败：服务端在报错之后把会话整个重置，未提交的那批当场作废，
        // 剩下的语句没有连接可跑（与 PG 的「中止态还能继续报错」是两回事）
        let tx = TxHandle::new(Box::new(OracleTx::begin(&p, "oracle-真机-script").unwrap()));
        let (run, tx) = run_script(
            &job,
            &p,
            &[
                format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (31, '好的')"),
                format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (31, '重复')"),
                format!("INSERT INTO {schema}.{tab} (EMPNO, ENAME) VALUES (32, '续跑的')"),
            ],
            100,
            true,
            Some(tx),
        );
        assert_eq!(run.runs.len(), 2, "会话被打断之后剩下的语句没有连接可跑：{:?}", run.runs.len());
        assert!(run.runs[1].result.is_err(), "{:?}", run.runs[1].result);
        assert!(run.rolled_back && !run.aborted_tx, "会话随错误重置＝这批已回滚");
        assert!(tx.is_none(), "事务连接已没了，句柄不该再还回工具条");
        assert_eq!(count_table(&key, &p, &p.service, &schema, &tab, None).unwrap(), 4, "整批回滚");
        oracle_teardown(&key, &schema, &tab);
    }
}
