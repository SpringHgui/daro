//! Snowflake 驱动：走官方 SQL API（HTTPS + JSON），不引 SDK。
//!
//! 为什么不引 `snowflake` 系 crate：Snowflake 没有像 MySQL / TDS 那样的公开
//! 原生协议库，社区 crate 实际也是包一层 HTTP，还额外拖进 Arrow 之类一大坨。
//! 这里用仓库已有的 `ureq` 直接打 REST，签名用依赖树里已有的 `ring`，
//! 安装包体积零增长。
//!
//! 与其余档不一样的三件事（都是服务端事实，不是驱动偷懒）：
//! - **没有长连接**：SQL API 每个请求自带 Bearer 令牌，会话态在服务端。
//!   `SESSIONS` 存的只是「这套参数探活过」这个事实，语义与其它档的句柄表对齐
//!   （`is_open` / `read_retry` 都看它）。
//! - **不认用户名 + 口令**：认证只有密钥对 JWT、OAuth 访问令牌、程序化访问
//!   令牌（PAT）。私钥只存路径，密钥内容不进配置文件、不进日志。
//! - **`SELECT` 要有计算仓库**：没仓库会被服务端拒（`000606: No active
//!   warehouse selected in the current session`），而 `SHOW` 类目录查询不需要。
//!   所以连接表单把 warehouse 当必填引导；探活走 `SHOW WAREHOUSES`，不占仓库。
//!   （口令 + MFA 这一认证组合 REST SQL API 根本不支持，不是驱动没做。）
//!
//! 方言口径：
//! - 三段名 `库.模式.表`（对象挂在模式节点下，目录与取数都按模式限定）
//! - 标识符双引号，内部 `"` 双写；未加引号建的对象名服务端存大写
//! - 分页 `LIMIT n OFFSET m`
//! - 结果按分区回：小结果 inline `data` 随首次响应（分区 0 在内）；慢查询先
//!   回 202，要按 `statementStatusUrl` 轮询；大结果首包只给 `resultUrl`，各分区
//!   带对象存储签名 URL（`partitions[].url` / `partitionInfo[].url`），后面还可能
//!   挂 `nextPartition` / `nextPage` 链——全部要跟完再拼行（见 `page_of`）
//! - JSON 值一律是字符串（数字如 `"1.0"`）；时间戳是 `2024-01-31T10:00:00.123
//!   +08:00` 这种 ISO 文本，显示前统一成网格/导出同一口径（`norm_ts`）；
//!   BINARY 回的是 base64，按 `0x` 大写十六进制渲染（与 SQL Server 档同款）。
//!   JSON `null` 才是 SQL NULL，空串 `""` 是**真的空串**——显示口径必须分开
//!
//! 只读门：与 ClickHouse 档同口径，只放 SELECT / WITH / SHOW / DESCRIBE / USE
//! / EXPLAIN 过 SQL 通道，写语句在客户端就拒（`writable` 恒 false，网格也不给
//! 改）。没有连真机回归之前不放开写回。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::Value as Json;

use crate::backend::TxHandle;
use crate::db_types::{ColMeta, ExecOutcome, RowKey, ScriptRun, SelectPage, StmtRun};

/// 查询页一次最多取回的行数（与其它档同一口径，超出只标「已截断」）。
pub const QUERY_ROW_LIMIT: usize = 5000;

/// 每库自带的默认模式：树里没给模式上下文时兜到它。
pub const DEFAULT_SCHEMA: &str = "PUBLIC";

/// 建连上限（秒）：树展开在 UI 线程同步探活，账号写错时不能把界面冻住。
const CONNECT_TIMEOUT_SECS: u64 = 10;

/// 目录类查询的整请求上限（秒）。
const CATALOG_TIMEOUT_SECS: u64 = 20;

/// 单次读取多久没数据算挂（秒）：大结果集分多批回，只要还在吐就不判挂。
const READ_TIMEOUT_SECS: u64 = 60;

/// SQL API 请求体的 `timeout`：服务端同步等结果的秒数，超了回 202。
const STATEMENT_TIMEOUT_SECS: u64 = 45;

/// 202 之后问状态的节奏与总窗口：SQL API 不推结果，只能轮询。
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const POLL_WINDOW: Duration = Duration::from_secs(180);

/// 提交语句的全局上限：服务端同步等 `STATEMENT_TIMEOUT_SECS` 才转 202，
/// 再留连接 + 读尾的余量。没有全局期限时，一个「每 55 秒滴一个字节」的响应
/// 能把目录 worker 顶死 10+45+60 秒——每个请求都必须带自己的死线。
const SUBMIT_GLOBAL: Duration = Duration::from_secs(STATEMENT_TIMEOUT_SECS + 15);

/// 轮询状态 URL 的单次全局上限：状态包很小，15 秒拿不到就是网络有问题。
const STATUS_GLOBAL: Duration = Duration::from_secs(15);

/// 抓 resultUrl / 分区数据的单次全局上限：大分区可能几十 MB，给足但有限。
const RESULT_GLOBAL: Duration = Duration::from_secs(120);

/// 幂等请求（GET / 带同一 requestId 的提交）对 429/5xx 的有界重试。
const MAX_HTTP_RETRIES: u32 = 3;

/// 退避基数与封顶：服务端给了 `Retry-After` 就听它的（封顶 BACKOFF_MAX，
/// 超窗由轮询那边的 until 兜底）。
const BACKOFF_MIN: Duration = Duration::from_millis(300);
const BACKOFF_MAX: Duration = Duration::from_secs(10);

/// 与其它档同一口径：真 NULL 显示成字面 `NULL`。
const NULL_TEXT: &str = "NULL";

/// JWT 官方最长 1 小时有效（写更长服务端也只认 1 小时），提前 10 分钟重签，
/// 免得正好卡在过期边界上报 `JWT token is expired`。
const JWT_TTL_SECS: i64 = 3000;

/// 本档的只读门文案（写语句在客户端就拒）。
pub const WRITE_DENIED: &str =
    "Snowflake 档当前只读：查询可跑，写语句（INSERT / UPDATE / DDL）请在 Snowflake 自己的客户端执行";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Params {
    /// 主机字段里填的东西：账号标识符（`xy12345` / `org-acct` /
    /// `xy12345.eu-central-1`）或完整主机名/URL（含 `snowflakecomputing`
    /// 任意后缀，或显式写了协议头）。
    pub account: String,
    /// 0 = 用默认的 443。
    pub port: u16,
    pub user: String,
    /// 现成令牌（PAT / OAuth 访问令牌）；非空时优先于私钥。
    /// 两类令牌共用这一个字段：令牌类型头按 JWT 三段结构判（`token_type_for`）。
    pub token: String,
    /// PKCS#8 私钥路径（`.p8` / `.pem`）：只读，不落盘、不进日志。
    pub key_path: String,
    pub warehouse: String,
    pub role: String,
    /// 会话默认库（页签当前库）；空 = 用用户的 DEFAULT_NAMESPACE。
    pub database: String,
}

/// 「已打开」的连接登记表（语义与其它档的句柄表对齐，见文件头）。
static SESSIONS: LazyLock<Mutex<HashMap<String, Params>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 密钥对模式下现签的 JWT 缓存（同一账号 + 用户 + 私钥路径复用），
/// 免得每条语句都重签一次 RSA。
static JWT_CACHE: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 在跑语句的 statement handle：任务号 → handle，「停止」按它发 cancel。
static RUNNING: LazyLock<Mutex<HashMap<u64, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

// ── URL / 认证 ──────────────────────────────────────────────────

impl Params {
    /// 服务地址。只给「裸账号标识符」拼官方域，其余原样过：
    /// - 写了协议头（`http://` / `https://`）：连协议一起照用——显式 http 是
    ///   用户的决定（本地测试 / 私有网关），不悄悄抬成 https
    /// - 含 `snowflakecomputing`（任意后缀）：已是完整主机名。域不止 `.com`：
    ///   `.cn`（中国档）、`.snowflakecomputing.mil`、GovCloud 与 PrivateLink
    ///   （`acc.aws.privatelink.snowflakecomputing.com`）都在这类，一律不拼后缀
    /// - 都不满足：按「账号标识符 + 官方域」拼。`xy12345` → `xy12345.snowflakecomputing.com`，
    ///   老式区域账号 `acc.eu-central-1` 的点本就是主机名一部分，拼在中间也对
    ///
    /// 端口：`port` 字段优先；没填且主机串里自带 `:端口` 就用它；再没有按协议默认。
    /// JWT 里要用的写法见 `jwt_account()`。
    fn base(&self) -> String {
        let raw = self.account.trim().trim_end_matches('/');
        let (scheme, rest, had_scheme) = if let Some(r) = raw.strip_prefix("http://") {
            ("http", r, true)
        } else if let Some(r) = raw.strip_prefix("https://") {
            ("https", r, true)
        } else {
            ("https", raw, false)
        };
        let host = if rest.contains("snowflakecomputing") || had_scheme {
            // 已是主机名 / URL：原样过，一个后缀都不拼
            rest.to_string()
        } else {
            format!("{rest}.snowflakecomputing.com")
        };
        let explicit = host.rsplit_once(':').map(|(_, p)| p).unwrap_or("");
        let host_port = !explicit.is_empty() && explicit.chars().all(|c| c.is_ascii_digit());
        let port = if self.port != 0 {
            self.port
        } else if host_port {
            return format!("{scheme}://{host}");
        } else {
            if scheme == "http" { 80 } else { 443 }
        };
        let host = if host_port { host.split_once(':').unwrap().0 } else { &host[..] };
        format!("{scheme}://{host}:{port}")
    }

    /// JWT 的 `iss` / `sub` 里用的账号本体（大写、不带区域、点换成连字符——
    /// 官方文档明说带点的账号标识符会让 JWT 失效）。三种写法都要落对：
    /// - `org-acct` / `XY12345`：本来就是本体，照抄
    /// - `xy12345.eu-central-1[.aws]`：老账号标识符，点后面是区域 / 云，刨掉
    /// - `xxx.snowflakecomputing.*`（含 `.cn` / privatelink）：完整域名，
    ///   先剥到 `snowflakecomputing` 之前再按上两条判
    fn jwt_account(&self) -> String {
        let mut raw = self.account.trim().to_string();
        for scheme in ["https://", "http://"] {
            if let Some(r) = raw.strip_prefix(scheme) {
                raw = r.to_string();
            }
        }
        let raw = raw.trim_end_matches('/').to_lowercase();
        // 域名写法：只保留官方域之前的部分（privatelink / 区域段一并刨掉）
        let raw = match raw.split_once("snowflakecomputing") {
            Some((head, _)) => head.trim_end_matches('.').to_string(),
            None => raw,
        };
        // 剥完还带点 = 老式「账号.区域[.云]」，只留第一段
        raw.split('.').next().unwrap_or("").to_uppercase()
    }

    /// 填了现成令牌就不碰私钥。
    fn uses_token(&self) -> bool {
        !self.token.trim().is_empty()
    }
}

/// DER 的长度字段：<128 走短形式，否则 `0x80|字节数` + 大端长度。
fn der_len(out: &mut Vec<u8>, n: usize) {
    if n < 128 {
        out.push(n as u8);
        return;
    }
    let bytes = n.to_be_bytes();
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len() - 1);
    let body = &bytes[first..];
    out.push(0x80 | body.len() as u8);
    out.extend_from_slice(body);
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    der_len(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

/// ring 给出的公钥 DER 是 PKCS#1 `RSAPublicKey`，而 Snowflake 的指纹按
/// X.509 `SubjectPublicKeyInfo` 算（等价 `openssl rsa -pubout -outform DER`），
/// 外面要再套一层 rsaEncryption 算法标识 + BIT STRING。
pub fn spki_from_pkcs1(pkcs1: &[u8]) -> Vec<u8> {
    // 1.2.840.113549.1.1.1，参数 NULL
    const RSA_ENCRYPTION: &[u8] = &[
        0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let alg = der_tlv(0x30, RSA_ENCRYPTION);
    // BIT STRING 首字节是「末尾未使用位」，整字节内容即 0
    let mut bit_body = Vec::with_capacity(pkcs1.len() + 1);
    bit_body.push(0);
    bit_body.extend_from_slice(pkcs1);
    let bits = der_tlv(0x03, &bit_body);
    let mut inner = alg;
    inner.extend_from_slice(&bits);
    der_tlv(0x30, &inner)
}

/// 公钥指纹：`SHA256:` + 公钥 SPKI DER 的 SHA-256 摘要（标准 base64）。
/// 与用户 `DESCRIBE USER` 里的 `RSA_PUBLIC_KEY_FP` 同一个值。
pub fn public_key_fp(spki_der: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, spki_der);
    format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD.encode(digest.as_ref())
    )
}

/// 从 PEM 里抠出 PKCS#8 私钥的 DER。带口令的私钥（`ENCRYPTED PRIVATE KEY`）
/// 明确拒绝——不做静默降级，报出去让用户转成未加密再填。
pub fn pkcs8_from_pem(pem: &str) -> Result<Vec<u8>, String> {
    if pem.contains("ENCRYPTED PRIVATE KEY") {
        return Err(
            "私钥带口令加密，daro 不解密；请先用 `openssl pkcs8 -topk8 -nocrypt` 转成未加密 PKCS#8"
                .to_string(),
        );
    }
    let begin = "-----BEGIN PRIVATE KEY-----";
    let end = "-----END PRIVATE KEY-----";
    // 必须成对：只找到 BEGIN 就取到文件尾，等于把截断的钥匙当好钥匙用
    let Some((_, rest)) = pem.split_once(begin) else {
        return Err("文件里找不到 `-----BEGIN PRIVATE KEY-----`（需要未加密的 PKCS#8 私钥）".to_string());
    };
    let Some((body, _)) = rest.split_once(end) else {
        return Err("私钥 PEM 缺少 `-----END PRIVATE KEY-----`（文件被截断？）".to_string());
    };
    base64::engine::general_purpose::STANDARD
        .decode(body.chars().filter(|c| !c.is_whitespace()).collect::<String>())
        .map_err(|e| format!("私钥 base64 解码失败：{e}"))
}

/// 现签一个 JWT：header / payload 用 base64url（无填充），签名 RS256。
/// `now` 传 Unix 秒，便于单测把时间钉死。
pub fn make_jwt(account: &str, user: &str, der: &[u8], fingerprint: &str, now: i64) -> Result<String, String> {
    let key = ring::signature::RsaKeyPair::from_pkcs8(der)
        .map_err(|_| "PKCS#8 解析失败：Snowflake 需要 RSA 私钥（2048 位及以上）".to_string())?;
    let qualified = format!("{}.{}", account.to_uppercase(), user.to_uppercase());
    let mut header = serde_json::Map::new();
    header.insert("alg".into(), Json::String("RS256".into()));
    header.insert("typ".into(), Json::String("JWT".into()));
    let mut payload = serde_json::Map::new();
    payload.insert("iss".into(), Json::String(format!("{qualified}.{fingerprint}")));
    payload.insert("sub".into(), Json::String(qualified));
    payload.insert("iat".into(), Json::from(now));
    payload.insert("exp".into(), Json::from(now + JWT_TTL_SECS));
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let msg = format!(
        "{}.{}",
        b64.encode(Json::Object(header).to_string().as_bytes()),
        b64.encode(Json::Object(payload).to_string().as_bytes())
    );
    let rng = ring::rand::SystemRandom::new();
    let mut sig = vec![0u8; key.public().modulus_len()];
    key.sign(&ring::signature::RSA_PKCS1_SHA256, &rng, msg.as_bytes(), &mut sig)
        .map_err(|e| format!("私钥签名失败：{e}"))?;
    Ok(format!("{msg}.{}", b64.encode(&sig)))
}

/// 令牌模式下的 `X-Snowflake-Authorization-Token-Type` 取值。SQL API 支持两种
/// 令牌认证，头写错服务端直接 390104 拒掉：
/// - Snowflake 程序化访问令牌（PAT）：不透明字母串，没有 `.` 分段
/// - OAuth 2.0 访问令牌：本账号体系签出来的就是 JWT 三段点分结构
///
/// 连接表单目前两类共用一个口令字段，这里按结构判型；真要混进非 JWT 结构的
/// OAuth 令牌，得给 Params 加显式的 auth_kind 字段（已在上层提 diff 需求）。
pub fn token_type_for(token: &str) -> &'static str {
    if token.split('.').count() == 3 {
        "OAUTH"
    } else {
        "PROGRAMMATIC_ACCESS_TOKEN"
    }
}

/// 本次请求用的 Bearer 令牌 + 令牌类型头的取值。
fn bearer(p: &Params) -> Result<(&'static str, String), String> {
    if p.uses_token() {
        let token = p.token.trim().to_string();
        let kind = token_type_for(&token);
        return Ok((kind, token));
    }
    let path = p.key_path.trim();
    if path.is_empty() {
        return Err("Snowflake 要私钥文件或访问令牌，两个都没填（用户名+口令这种组合 SQL API 协议本身不支持）".to_string());
    }
    if p.user.trim().is_empty() {
        return Err("Snowflake 密钥对认证必须填用户名".to_string());
    }
    let cache_key = format!("{}|{}|{}", p.base(), p.user.trim(), path);
    // 锁中毒只说明别处有人 panic，缓存本身的结构仍完好，剥出内部数据继续用，
    // 不能在这里把整个 UI 线程带崩
    if let Some((jwt, issued)) = JWT_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
        .cloned()
    {
        if issued.elapsed() < Duration::from_secs(JWT_TTL_SECS as u64 - 60) {
            return Ok(("KEYPAIR_JWT", jwt));
        }
    }
    let pem =
        std::fs::read_to_string(path).map_err(|e| format!("读私钥文件失败（{path}）：{e}"))?;
    let der = pkcs8_from_pem(&pem)?;
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der)
        .map_err(|_| "PKCS#8 解析失败：Snowflake 需要 RSA 私钥（2048 位及以上）".to_string())?;
    // ring 的 AsRef<[u8]> 给的是 PKCS#1，指纹要按 SPKI 算
    let fp = public_key_fp(&spki_from_pkcs1(key.public().as_ref()));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let jwt = make_jwt(&p.jwt_account(), p.user.trim(), &der, &fp, now)?;
    JWT_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cache_key, (jwt.clone(), Instant::now()));
    Ok(("KEYPAIR_JWT", jwt))
}

// ── 发请求 ───────────────────────────────────────────────────────

/// 一次 REST 往返：状态码 + 解析好的 JSON 正文 + 退避提示。
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: Json,
    /// `Retry-After` 响应头（秒）。只解数字秒形态——SQL API 的 429/503 回的就是
    /// 这个；HTTP-date 形态见注释里的兜底。
    pub retry_after: Option<Duration>,
}

impl Reply {
    fn str_field(&self, key: &str) -> Option<&str> {
        self.body.get(key).and_then(Json::as_str)
    }
}

/// 请求体里的会话上下文：库 / 仓库 / 角色，空着就不发，让服务端用用户级
/// 默认值（`DEFAULT_NAMESPACE` / `DEFAULT_WAREHOUSE` / `DEFAULT_ROLE`）。
/// 模式不发：取数一律走三段全限定名，发 `PUBLIC` 反而盖掉用户自己的默认模式。
fn session_ctx(p: &Params) -> Json {
    let mut ctx = serde_json::Map::new();
    if !p.database.trim().is_empty() {
        ctx.insert("database".into(), Json::String(p.database.trim().to_string()));
    }
    if !p.warehouse.trim().is_empty() {
        ctx.insert("warehouse".into(), Json::String(p.warehouse.trim().to_string()));
    }
    if !p.role.trim().is_empty() {
        ctx.insert("role".into(), Json::String(p.role.trim().to_string()));
    }
    Json::Object(ctx)
}

/// 每个请求一个 UUID（SQL API 的 `requestId`，服务端按它做去重）。
fn request_id() -> String {
    let mut bytes = [0u8; 16];
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_err() {
        // 取不到随机源也要保证唯一：退化成「时间戳 + 进程号 + 计数」。
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = (nanos as u64) ^ ((std::process::id() as u64) << 32) ^ NEXT_JOB.load(Ordering::Relaxed);
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        bytes[8..].copy_from_slice(&NEXT_JOB.load(Ordering::Relaxed).to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]
    )
}

/// 发一个请求。要点：
/// - `path` 可以是账号相对路径（拼 `base()` + `requestId`），也可以是服务端给的
///   绝对 URL（`resultUrl` / 分区签名 URL）：绝对 URL **原样发**，一个查询参数都
///   不加——对象存储的签名覆盖整条 query，多拼个 `requestId` 直接 403
/// - `rid` 传固定值可让重试携带同一 requestId（服务端按它去重，提交不会跑两遍）；
///   传 None 每次现生成
/// - `global` 必给：按角色定死线（提交 `SUBMIT_GLOBAL`、状态 `STATUS_GLOBAL`、
///   数据 `RESULT_GLOBAL`），防一个慢响应吊死 worker
/// - TLS 走系统信任库（`RootCerts::PlatformVerifier`）：企业内网 TLS 拦截代理的
///   根证书装在系统里就能认
fn send(
    p: &Params,
    bearer: &str,
    token_type: &str,
    method: Method,
    path: &str,
    query: &str,
    body: Option<&Json>,
    global: Option<Duration>,
    rid: Option<&str>,
) -> Result<Reply, String> {
    let mut builder = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(CONNECT_TIMEOUT_SECS)))
        .timeout_per_read(Some(Duration::from_secs(READ_TIMEOUT_SECS)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        // 服务端答了 4xx/5xx 也要拿到正文读 code/message，不能先炸成传输错误
        .http_status_as_error(false);
    let global = global.unwrap_or(RESULT_GLOBAL);
    builder = builder.timeout_global(Some(global));
    let agent: ureq::Agent = builder.build().into();
    let absolute = path.starts_with("http://") || path.starts_with("https://");
    let mut url = if absolute {
        path.to_string()
    } else {
        format!("{}{}", p.base(), path)
    };
    if !query.is_empty() {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(query);
    }
    if !absolute {
        let fresh;
        let rid = match rid {
            Some(r) => r,
            None => {
                fresh = request_id();
                &fresh
            }
        };
        url.push_str(&format!("{}requestId={}", if url.contains('?') { '&' } else { '?' }, rid));
    }
    // GET 本来不带正文，抬成 WithBody 好让两种方法共用同一条 header / config 链；
    // 空正文的 GET 不影响对象存储签名（签名只覆盖 query）
    let request = match method {
        Method::Get => agent.get(&url).force_send_body(),
        Method::Post => agent.post(&url),
    };
    let request = request
        .header("Authorization", &format!("Bearer {bearer}"))
        .header("X-Snowflake-Authorization-Token-Type", token_type)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    // 能走到 Err 分支的只有传输层失败（连不上 / 超时 / 响应被截）；服务端答了
    // 但语句报错说明通道是通的，重连解决不了。
    // ureq 这边没开 json 特性，正文自己序列化后按字符串发。
    let mut response = match body {
        Some(b) => request.send(serde_json::to_string(b).map_err(|e| e.to_string())?),
        None => request.send(""),
    }
    .map_err(|e| format!("Snowflake 请求失败：{e}"))?;
    let status = response.status().as_u16();
    // Retry-After 只认数字秒；HTTP-date 形态（要按时区差换算）SQL API 不返回，
    // 真遇到就退回本地退避序列
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取 Snowflake 响应失败：{e}"))?;
    let body: Json = if text.trim().is_empty() {
        Json::Null
    } else {
        // 非 JSON（网关 HTML / 纯文本）也要报得出去，原样留着当错误正文
        serde_json::from_str(&text).unwrap_or_else(|_| Json::String(text))
    };
    Ok(Reply { status, body, retry_after })
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Post,
}

/// 指数退避：服务端给了 `Retry-After` 听它的，否则 300ms/600ms/900ms…，封顶
/// `BACKOFF_MAX`（免得一个坏网关用大 Retry-After 把 worker 睡死；轮询循环另有
/// 自己的 until 兜底）。
fn backoff(reply_after: Option<Duration>, attempt: u32) -> Duration {
    reply_after
        .unwrap_or_else(|| BACKOFF_MIN.saturating_mul(attempt.max(1)))
        .min(BACKOFF_MAX)
}

/// 服务端错误文案：SQL API 把 `code` / `message` / `sqlState` 放在正文里，
/// 三样都拼出去，用户拿着错误码能直接查官方文档。
fn err_text(reply: &Reply, fallback: &str) -> String {
    let code = reply.str_field("code").unwrap_or("");
    let message = reply.str_field("message").unwrap_or("");
    let state = reply.str_field("sqlState").unwrap_or("");
    // 非 JSON 正文时 `body` 是个字符串值，直接把它当消息
    let message = if message.is_empty() {
        match &reply.body {
            Json::String(s) if !s.trim().is_empty() => s.trim(),
            _ => fallback,
        }
    } else {
        message
    };
    match (code.is_empty(), state.is_empty()) {
        (true, true) => message.to_string(),
        (false, true) => format!("{message}（错误码 {code}）"),
        (true, false) => format!("{message}（SQLSTATE {state}）"),
        (false, false) => format!("{message}（错误码 {code}，SQLSTATE {state}）"),
    }
}

/// 提交一条语句并等到有结果：200 直接吃回包，202 轮询状态 URL。
/// `job` 非空时把 statement handle 挂到该任务名下，供「停止」cancel。
///
/// 提交带固定 requestId 重试：服务端按 requestId 去重，429/5xx 重发不会把语句
/// 跑两遍；其余非 2xx 是语义错误（SQL 错 / 权限 / 认证），重试没有意义。
fn submit(
    p: &Params,
    sql: &str,
    ctx: &Json,
    job: Option<u64>,
    window: Duration,
) -> Result<Reply, String> {
    let (token_type, bearer) = bearer(p)?;
    let mut body = ctx.as_object().cloned().unwrap_or_default();
    body.insert("statement".into(), Json::String(sql.to_string()));
    body.insert("timeout".into(), Json::from(STATEMENT_TIMEOUT_SECS));
    let body = Json::Object(body);
    let rid = request_id();
    let mut attempt = 0u32;
    let reply = loop {
        let reply = send(
            p,
            &bearer,
            token_type,
            Method::Post,
            "/api/v2/statements",
            "",
            Some(&body),
            Some(SUBMIT_GLOBAL),
            Some(&rid),
        )?;
        if matches!(reply.status, 429 | 502 | 503 | 504) && attempt < MAX_HTTP_RETRIES {
            attempt += 1;
            std::thread::sleep(backoff(reply.retry_after, attempt));
            continue;
        }
        break reply;
    };
    match reply.status {
        200 => {
            if let Some(id) = job {
                attach_handle(id, reply.str_field("statementHandle").unwrap_or(""));
            }
            Ok(reply)
        }
        202 => poll(p, token_type, &bearer, &reply, job, window),
        // 认证类失败要说「怎么修」，不能只丢一个 401 出去
        401 | 403 | 440 => Err(format!(
            "Snowflake 拒绝认证（HTTP {}）：{}——检查令牌是否过期、类型是否匹配（PAT / OAuth / 密钥对 JWT），密钥对模式还要确认用户已绑定公钥",
            reply.status,
            err_text(&reply, "凭据被拒")
        )),
        _ => Err(err_text(&reply, "提交语句失败")),
    }
}

/// GET 的有界重试通道：幂等，429/5xx 按 `Retry-After` 退避后重发。
fn get_retry(
    p: &Params,
    token_type: &str,
    bearer: &str,
    path: &str,
    query: &str,
    global: Duration,
) -> Result<Reply, String> {
    let mut attempt = 0u32;
    loop {
        let reply = send(p, bearer, token_type, Method::Get, path, query, None, Some(global), None)?;
        if (reply.status == 429 || reply.status >= 500) && attempt < MAX_HTTP_RETRIES {
            attempt += 1;
            std::thread::sleep(backoff(reply.retry_after, attempt));
            continue;
        }
        return Ok(reply);
    }
}

/// 202 之后按 `statementStatusUrl` 轮询到「有结果形状」为止。
///
/// 判完不只认状态码：done 的口径是 200 **或** 正文里已经出现 `data` /
/// `queryResultFormat`（SQL API 异步完成后状态 URL 转 200 回全量；个别版本
/// 202 正文里就带数据）。轮询拿到的 429/5xx 在 `get_retry` 里退避重试过，
/// 出重试窗后仍 429 就当「还在跑」按 Retry-After 缓一口气再问。
/// 202 阶段响应里若带 `resultUrl` 而终包没有，合并进去再交给 `page_of` 取数。
fn poll(
    p: &Params,
    token_type: &str,
    bearer: &str,
    started: &Reply,
    job: Option<u64>,
    window: Duration,
) -> Result<Reply, String> {
    let handle = started
        .str_field("statementHandle")
        .ok_or("服务端回 202 却没给 statementHandle")?
        .to_string();
    if let Some(id) = job {
        attach_handle(id, &handle);
    }
    let path = started
        .str_field("statementStatusUrl")
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("/api/v2/statements/{handle}"));
    let until = Instant::now() + window;
    loop {
        let reply = get_retry(p, token_type, bearer, &path, "running=true", STATUS_GLOBAL)?;
        if reply.status == 404 {
            return Err(format!(
                "语句状态已过期（HTTP 404）：statement {handle} 服务端已不认识，请重新执行查询"
            ));
        }
        let has_data = reply.body.get("data").is_some_and(Json::is_array)
            || reply.body.get("queryResultFormat").is_some();
        if reply.status == 200 || (reply.status == 202 && has_data) {
            let mut out = reply;
            if out.body.get("resultUrl").and_then(Json::as_str).unwrap_or("").is_empty() {
                if let Some(u) = started.str_field("resultUrl").filter(|u| !u.trim().is_empty()) {
                    if let Some(obj) = out.body.as_object_mut() {
                        obj.insert("resultUrl".into(), Json::String(u.to_string()));
                    }
                }
            }
            return Ok(out);
        }
        match reply.status {
            // 还在跑 / 被限流：等一会再问，节奏听 Retry-After，没有就按固定节奏
            202 | 429 | 500..=599 => {
                if Instant::now() >= until {
                    return Err(format!(
                        "查询超过 {} 秒仍未完成（statement {handle}）",
                        window.as_secs()
                    ));
                }
                let wait = reply.retry_after.unwrap_or(POLL_INTERVAL);
                let left = until.saturating_duration_since(Instant::now());
                std::thread::sleep(wait.min(left));
            }
            _ => return Err(err_text(&reply, "查询执行失败")),
        }
    }
}

fn attach_handle(job: u64, handle: &str) {
    if !handle.is_empty() {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job, handle.to_string());
    }
}

fn detach_handle(job: u64) {
    RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&job);
}

// ── 回包 → 网格 ──────────────────────────────────────────────────

/// `resultSetMetaData.rowType` 的一项 → 列元数据。Snowflake 的类型名是全大写，
/// `FIXED` 还要按 precision / scale 翻成网格里看得懂的写法。
pub fn column_of(rt: &Json) -> ColMeta {
    let name = rt.get("name").and_then(Json::as_str).unwrap_or("").to_string();
    let ty = rt.get("type").and_then(Json::as_str).unwrap_or("TEXT");
    let precision = rt.get("precision").and_then(Json::as_i64).unwrap_or(0);
    let scale = rt.get("scale").and_then(Json::as_i64).unwrap_or(0);
    let text = match ty {
        "FIXED" if scale > 0 => format!("DECIMAL({precision},{scale})"),
        "FIXED" if (1..=9).contains(&precision) => "INT".to_string(),
        "FIXED" if (10..=18).contains(&precision) => "BIGINT".to_string(),
        "FIXED" => "DECIMAL(38,0)".to_string(),
        "REAL" | "DECFLOAT" => "FLOAT".to_string(),
        "TEXT" | "VARCHAR" | "STRING" => "VARCHAR".to_string(),
        "BINARY" => "VARBINARY".to_string(),
        other => other.to_string(),
    };
    let numeric = matches!(ty, "FIXED" | "REAL" | "DECFLOAT");
    // 本档不开网格写回（见文件头「只读门」），writable 恒 false，
    // 上层据此把单元格编辑入口灰掉。
    let mut meta = ColMeta::new(name, text, numeric);
    meta.writable = false;
    meta
}

/// 一个回包值 → 网格文本（类型盲版：只分 NULL / 原样）。
pub fn value_text(v: &Json) -> String {
    match v {
        Json::Null => NULL_TEXT.to_string(),
        Json::String(s) => s.clone(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// BINARY 渲染：v2 回的是 base64，按 SQL Server 档同款口径打成 `0x` + 大写
/// 十六进制。解不出 base64 就原样给出去，不猜。
pub fn binary_hex(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return s.to_string();
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(t) else {
        return s.to_string();
    };
    use std::fmt::Write as _;
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for b in &bytes {
        let _ = write!(out, "{b:02X}");
    }
    out
}

/// 时间戳文本归一：`2024-01-31T10:00:00.123Z` / `…+0800` / `… +08:00` 统一成
/// `2024-01-31 10:00:00.123 +00:00` / `… +08:00`。网格与导出读的是同一份单元格
/// 文本，在这里归一次，两边自然一致。不像时间戳的原样返回。
pub fn norm_ts(s: &str) -> String {
    let t = s.trim();
    let b = t.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return t.to_string();
    }
    let (clock, off) = match t[11..].find(['+', '-']) {
        Some(i) => {
            let i = 11 + i;
            (&t[..i], Some(&t[i..]))
        }
        None if t.ends_with('Z') || t.ends_with('z') => (&t[..t.len() - 1], Some("+00:00")),
        None => (t, None),
    };
    let mut out = String::with_capacity(t.len() + 3);
    out.push_str(&clock[..10]);
    out.push(' ');
    out.push_str(clock[11..].trim_end());
    if let Some(o) = off {
        let o = o.trim();
        out.push(' ');
        match o.len() {
            3 => out.push_str(&format!("{o}:00")),  // +08 → +08:00
            5 if !o.contains(':') => {
                out.push_str(&o[..3]);
                out.push(':');
                out.push_str(&o[3..]); // +0800 → +08:00
            }
            _ => out.push_str(o),
        }
    }
    out
}

/// 按列类型渲染回包值：BINARY 走十六进制、TIMESTAMP_* 归一，其余同 `value_text`。
/// `ty` 是 `ColMeta::ty`（可能是 `VARBINARY(8388608)` / `TIMESTAMP_LTZ(9)` 带长度），
/// 先剥括号再判。
pub fn value_text_col(ty: &str, v: &Json) -> String {
    let base = ty.split('(').next().unwrap_or(ty).trim().to_ascii_uppercase();
    if base == "VARBINARY" || base == "BINARY" {
        return match v {
            Json::String(s) => binary_hex(s),
            other => value_text(other),
        };
    }
    if base.starts_with("TIMESTAMP") {
        return match v {
            Json::String(s) => norm_ts(s),
            other => value_text(other),
        };
    }
    value_text(v)
}

/// `data` 的一行 → 按列序取值（带列形版：网格与导出都吃这个）。
/// 默认形态是「行 = 值数组」；官方也允许服务端按列名给对象（`format` 非
/// jsonv2 时），两种都吃，缺的位置补 NULL。
pub fn row_cells_typed(row: &Json, cols: &[ColMeta]) -> Vec<String> {
    let blank = || vec![NULL_TEXT.to_string(); cols.len()];
    match row {
        Json::Array(vals) => {
            let mut cells = blank();
            for (i, (v, c)) in vals.iter().zip(cols.iter()).take(cols.len()).enumerate() {
                cells[i] = value_text_col(&c.ty, v);
            }
            cells
        }
        Json::Object(map) => {
            let mut cells = blank();
            for (i, c) in cols.iter().enumerate() {
                if let Some(v) = map.get(&c.name).or_else(|| map.get(&c.name.to_lowercase())) {
                    cells[i] = value_text_col(&c.ty, v);
                }
            }
            cells
        }
        _ => blank(),
    }
}

/// `data` 的一行 → 按列序取值（类型盲版，留给单测与兜底路径用）。
pub fn row_cells(row: &Json, names: &[String]) -> Vec<String> {
    let blank = || names.iter().map(|_| NULL_TEXT.to_string()).collect::<Vec<_>>();
    match row {
        Json::Array(vals) => {
            let mut cells = blank();
            for (i, v) in vals.iter().enumerate().take(names.len()) {
                cells[i] = value_text(v);
            }
            cells
        }
        Json::Object(map) => {
            let mut cells = blank();
            for (i, n) in names.iter().enumerate() {
                if let Some(v) = map.get(n).or_else(|| map.get(&n.to_lowercase())) {
                    cells[i] = value_text(v);
                }
            }
            cells
        }
        _ => blank(),
    }
}

/// 把一个分区的 `data` 追加进行集（按列形渲染）。返回是否真收到了行。
fn push_rows(rows: &mut Vec<Vec<String>>, data: Option<&Json>, cols: &[ColMeta]) -> bool {
    let Some(list) = data.and_then(Json::as_array) else {
        return false;
    };
    if list.is_empty() {
        return false;
    }
    rows.extend(list.iter().map(|row| row_cells_typed(row, cols)));
    true
}

/// 取一份 JSON 文档（resultUrl / 分区 URL / nextPartition 链）：绝对 URL 原样
/// GET，签名参数不碰；404 = 服务端临时存储的 URL 过期（默认几小时），单独报
/// 「重跑」而不是套通用失败。
fn fetch_json(p: &Params, token_type: &str, bearer: &str, url: &str, what: &str) -> Result<Json, String> {
    let reply = get_retry(p, token_type, bearer, url, "", RESULT_GLOBAL)?;
    match reply.status {
        200 => Ok(reply.body),
        404 => Err(format!(
            "{what} 已不存在（HTTP 404）：Snowflake 侧的结果已过期，请重新执行查询"
        )),
        s => Err(format!("取{what}失败（HTTP {s}）：{}", err_text(&reply, "无说明"))),
    }
}

/// 回包（含 resultUrl 间接层与全部分区）→ 一页网格。
///
/// `columns` 传空（查询页）时用回包 `rowType` 的列形；非空（表页）沿用目录
/// 给的元数据，顺序与回包一致。
fn page_of(p: &Params, first: &Reply, columns: Vec<ColMeta>, max_rows: usize) -> Result<SelectPage, String> {
    if first.status != 200 {
        return Err(err_text(first, "查询失败"));
    }
    let (token_type, bearer) = bearer(p)?;
    // 「主文档」带 rowType + 首批数据：默认就是提交/轮询的回包本体；
    // 大结果时首包只有元数据 + resultUrl，真数据挂在 resultUrl 后面
    let from_meta = columns.is_empty();
    let mut doc = first.body.clone();
    fn row_type_of(doc: &Json) -> Vec<Json> {
        doc.get("resultSetMetaData")
            .and_then(|m| m.get("rowType"))
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
    }
    let mut cols = if from_meta {
        row_type_of(&doc).iter().map(column_of).collect::<Vec<_>>()
    } else {
        columns
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut inline = push_rows(&mut rows, doc.get("data"), &cols);
    if !inline {
        if let Some(u) = doc
            .get("resultUrl")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
        {
            doc = fetch_json(p, token_type, &bearer, &u, "resultUrl")?;
            if from_meta {
                cols = row_type_of(&doc).iter().map(column_of).collect::<Vec<_>>();
            }
            inline = push_rows(&mut rows, doc.get("data"), &cols);
        }
    }
    // 后续分区：`partitions[].url` / `partitionInfo[].url` 是带签名的绝对 URL，
    // 原样 GET；老式不带 url 的按 `statementHandle + partition=N` 补取。
    // 分区 0 若已随主文档 inline 给过就跳过，没有 url 也跳过（没得取）。
    let parts = doc
        .get("resultSetMetaData")
        .and_then(|m| m.get("partitionInfo"))
        .and_then(Json::as_array)
        .or_else(|| doc.get("partitions").and_then(Json::as_array))
        .cloned()
        .unwrap_or_default();
    let handle = first.str_field("statementHandle").unwrap_or("").to_string();
    for (pos, part) in parts.iter().enumerate() {
        if rows.len() >= max_rows {
            break;
        }
        let index = part.get("index").and_then(Json::as_u64).unwrap_or(pos as u64) as usize;
        let url = part
            .get("url")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty());
        if index == 0 && (inline || url.is_none()) {
            continue;
        }
        let mut batch = match url {
            Some(u) => fetch_json(p, token_type, &bearer, u, &format!("结果分区 {index}"))?,
            None => {
                if handle.is_empty() {
                    continue;
                }
                let reply = get_retry(
                    p,
                    token_type,
                    &bearer,
                    &format!("/api/v2/statements/{handle}"),
                    &format!("partition={index}"),
                    RESULT_GLOBAL,
                )?;
                match reply.status {
                    200 => reply.body,
                    404 => {
                        return Err(format!(
                            "结果分区 {index} 已过期（HTTP 404）：statement {handle} 服务端已不认识，请重新执行查询"
                        ))
                    }
                    _ => return Err(err_text(&reply, "取结果分区失败")),
                }
            }
        };
        // nextPartition 链：一个分区可能被拆成多段文件，取到链断为止
        loop {
            push_rows(&mut rows, batch.get("data"), &cols);
            if rows.len() >= max_rows {
                break;
            }
            let next = batch
                .get("nextPartition")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_string);
            match next {
                Some(n) => batch = fetch_json(p, token_type, &bearer, &n, "nextPartition")?,
                None => break,
            }
        }
    }
    // 顶层 nextPage 链：异步结果分批物化时首文档只带下一页指针
    let mut next = doc
        .get("nextPage")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    while let Some(n) = next {
        if rows.len() >= max_rows {
            break;
        }
        doc = fetch_json(p, token_type, &bearer, &n, "nextPage")?;
        push_rows(&mut rows, doc.get("data"), &cols);
        next = doc
            .get("nextPage")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);
    }
    let truncated = rows.len() > max_rows;
    rows.truncate(max_rows);
    let keys = vec![RowKey::new(); rows.len()];
    Ok(SelectPage {
        fetch_ms: 0,
        columns: cols,
        rows,
        keys,
        truncated,
    })
}

// ── 目录查询 ─────────────────────────────────────────────────────

/// 目录类查询：回包整页给调用方（SHOW 的列序不固定，名字列要按列名找）。
fn catalog_page(p: &Params, sql: &str) -> Result<SelectPage, String> {
    let reply = submit(p, sql, &session_ctx(p), None, Duration::from_secs(CATALOG_TIMEOUT_SECS))?;
    page_of(p, &reply, Vec::new(), QUERY_ROW_LIMIT)
}

/// 方言标识符：双引号，内部 `"` 双写。Snowflake 对未加引号的名字一律存大写，
/// 所以大小写敏感的对象必须引。
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 三段限定名 `库.模式.表`；模式空时补 `PUBLIC`，库空时退成两段。
pub fn qualify(db: &str, schema: &str, table: &str) -> String {
    let schema = if schema.trim().is_empty() {
        DEFAULT_SCHEMA
    } else {
        schema.trim()
    };
    if db.trim().is_empty() {
        return format!("{}.{}", quote_ident(schema), quote_ident(table));
    }
    format!(
        "{}.{}.{}",
        quote_ident(db.trim()),
        quote_ident(schema),
        quote_ident(table)
    )
}

/// SHOW 回包里按列名取一列（列名大小写按服务端原样，比较时忽略）。
/// `SHOW WAREHOUSES` 第一列就是 name，而 `SHOW DATABASES` 第一列是
/// created_on——所以不能图省事按位置取。
fn col_named(page: &SelectPage, want: &str) -> Vec<String> {
    let Some(ix) = page
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(want))
    else {
        return Vec::new();
    };
    page.rows
        .iter()
        .filter_map(|r| r.get(ix).cloned())
        .filter(|v| !v.is_empty() && v != NULL_TEXT)
        .collect()
}

pub fn open(key: &str, p: &Params) -> Result<(), String> {
    // 先探一次活：私钥读不出来 / 账号写错要在这里就报出去，而不是等树展开时
    // 每条 SHOW 各失败一次。
    probe(p)?;
    SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string(), p.clone());
    Ok(())
}

pub fn is_open(key: &str) -> bool {
    SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(key)
}

pub fn ensure(key: &str, p: &Params) -> Result<(), String> {
    if is_open(key) {
        return Ok(());
    }
    open(key, p)
}

pub fn close(key: &str) {
    SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
}

/// 与其它档同名：按「连接名-」前缀清登记（本档一条连接一份，接口留着上层
/// 不用分引擎写）。
pub fn close_prefix(prefix: &str) {
    SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|k, _| !k.starts_with(prefix));
}

/// 探活走 `SHOW WAREHOUSES`：目录类查询不占计算仓库，账号通了就回东西。
/// 拿 `SELECT 1` 探会被「没仓库」的 000606 顶回来，那不是连接问题。
pub fn probe(p: &Params) -> Result<(), String> {
    catalog_page(p, "SHOW WAREHOUSES").map(|_| ())
}

/// 账号级库清单。
pub fn try_list_databases(p: &Params) -> Result<Vec<String>, String> {
    Ok(col_named(&catalog_page(p, "SHOW DATABASES")?, "name"))
}

/// 某库下的模式（树上模式层与结构同步都用它）。
pub fn try_list_schemas(p: &Params, db: &str) -> Result<Vec<String>, String> {
    let sql = format!("SHOW SCHEMAS IN {}", quote_ident(db));
    Ok(col_named(&catalog_page(p, &sql)?, "name"))
}

/// 树里对象挂在模式节点下面，目录查询一律按模式收口（`SHOW … IN SCHEMA`），
/// 否则同一个库的其它模式的对象会串到每个模式节点下。模式空时兜 `PUBLIC`。
fn in_schema(db: &str, schema: &str) -> String {
    let schema = if schema.trim().is_empty() {
        DEFAULT_SCHEMA
    } else {
        schema.trim()
    };
    format!("SCHEMA {}.{}", quote_ident(db), quote_ident(schema))
}

/// `SHOW TABLES` 在 Snowflake 只回基表（视图走 `SHOW VIEWS`），不用再相减。
pub fn try_list_tables(p: &Params, db: &str, schema: &str) -> Result<Vec<String>, String> {
    let sql = format!("SHOW TABLES IN {}", in_schema(db, schema));
    Ok(col_named(&catalog_page(p, &sql)?, "name"))
}

pub fn try_list_views(p: &Params, db: &str, schema: &str) -> Result<Vec<String>, String> {
    let sql = format!("SHOW VIEWS IN {}", in_schema(db, schema));
    Ok(col_named(&catalog_page(p, &sql)?, "name"))
}

/// Snowflake 的「物化视图」是 dynamic table（定时刷新），语义与别家差得远，
/// 混进物化视图组会误导用户，所以这组留空。
pub fn try_list_matviews(_p: &Params, _db: &str, _schema: &str) -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

/// 存储过程 + 函数一起列，树里归在同一组（与 MySQL 档同口径）。
/// 任何一次 SHOW 失败都要报出去——吞掉就是树上的「静默短树」，用户以为没有
/// 存储过程，实际是权限/网络问题。
pub fn try_list_routines(p: &Params, db: &str, schema: &str) -> Result<Vec<String>, String> {
    let scope = in_schema(db, schema);
    let mut out = Vec::new();
    for kind in ["PROCEDURES", "FUNCTIONS"] {
        let sql = format!("SHOW {kind} IN {scope}");
        out.extend(col_named(&catalog_page(p, &sql)?, "name"));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// 列元数据：`SHOW COLUMNS IN TABLE` 一次给全（列名 / 类型 / precision / scale）。
pub fn try_table_columns(p: &Params, db: &str, schema: &str, table: &str) -> Result<Vec<ColMeta>, String> {
    let sql = format!("SHOW COLUMNS IN TABLE {}", qualify(db, schema, table));
    let reply = submit(p, &sql, &session_ctx(p), None, Duration::from_secs(CATALOG_TIMEOUT_SECS))?;
    let page = page_of(p, &reply, Vec::new(), QUERY_ROW_LIMIT)?;
    let col = |name: &str| {
        page.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    };
    let (Some(ni), Some(ti)) = (col("column_name"), col("data_type")) else {
        return Err("SHOW COLUMNS 回包里找不到 column_name / data_type 列".to_string());
    };
    let pi = col("precision");
    let si = col("scale");
    let mut cols = Vec::with_capacity(page.rows.len());
    for row in &page.rows {
        let name = row.get(ni).cloned().unwrap_or_default();
        let ty = row.get(ti).cloned().unwrap_or_default();
        let precision = pi.and_then(|i| row.get(i)).and_then(|v| v.trim().parse().ok());
        let scale = si.and_then(|i| row.get(i)).and_then(|v| v.trim().parse().ok());
        cols.push(map_column(&name, &ty, precision, scale));
    }
    Ok(cols)
}

/// `SHOW COLUMNS` 的类型文案已经是 `NUMBER(38,0)` / `VARCHAR(16777216)` 这种
/// 可读形式，这里只统一数值判定与 DECIMAL 的写法。
pub fn map_column(name: &str, ty: &str, precision: Option<i64>, scale: Option<i64>) -> ColMeta {
    let base = ty.split('(').next().unwrap_or(ty).trim().to_ascii_uppercase();
    let numeric = matches!(
        base.as_str(),
        "NUMBER"
            | "DECIMAL"
            | "NUMERIC"
            | "INT"
            | "INTEGER"
            | "BIGINT"
            | "SMALLINT"
            | "TINYINT"
            | "BYTEINT"
            | "FLOAT"
            | "FLOAT4"
            | "FLOAT8"
            | "DOUBLE"
            | "REAL"
            | "DECFLOAT"
    );
    let text = match (base.as_str(), precision, scale) {
        ("NUMBER" | "DECIMAL" | "NUMERIC", Some(p), Some(s)) if s > 0 => format!("DECIMAL({p},{s})"),
        (b, _, _) => b.to_string(),
    };
    let mut meta = ColMeta::new(name, text, numeric);
    meta.writable = false;
    meta
}

/// 某库下的「表 → 列」，查询编辑器补全用；一次查完。错误传播版：上层想
/// 把「补全拉不到列」报出来的话用它（backend.rs 侧 diff 需求见交付说明）。
pub fn try_all_columns_by_table(p: &Params, db: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let sql = format!("SHOW COLUMNS IN DATABASE {}", quote_ident(db));
    let page = catalog_page(p, &sql)?;
    let ix = |name: &str| {
        page.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    };
    let (Some(ci), Some(ti)) = (ix("column_name"), ix("table_name")) else {
        return Err("SHOW COLUMNS 回包里找不到 column_name / table_name 列".to_string());
    };
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for row in &page.rows {
        let (Some(name), Some(table)) = (row.get(ci), row.get(ti)) else {
            continue;
        };
        if name.is_empty() || table.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((t, cols)) if t == table => cols.push(name.clone()),
            _ => out.push((table.clone(), vec![name.clone()])),
        }
    }
    Ok(out)
}

/// 补全入口的宽松版：与其它档同约定——拉不到就空着，不打断输入。
/// 错误版见 `try_all_columns_by_table`。
pub fn all_columns_by_table(p: &Params, db: &str) -> Vec<(String, Vec<String>)> {
    try_all_columns_by_table(p, db).unwrap_or_default()
}

// ── 行取数 ───────────────────────────────────────────────────────

/// 表页取数的 SQL（状态栏也展示这条）。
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
    let list = if cols.is_empty() {
        "*".to_string()
    } else {
        cols.iter()
            .map(|c| quote_ident(&c.name))
            .collect::<Vec<_>>()
            .join(", ")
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
    format!(
        "SELECT {list} FROM {}{where_part}{order_part} LIMIT {} OFFSET {}",
        qualify(db, schema, table),
        // 只有行数要夹：偏移量夹到 ≥1 会让首页白白跳过一行
        cap(limit),
        offset
    )
}

fn cap(n: usize) -> usize {
    n.clamp(1, QUERY_ROW_LIMIT)
}

/// 表页取数：先查目录拿列形，再按三段限定名取一页。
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
    let cols = try_table_columns(p, db, schema, table)?;
    // 多取一行探「后面还有没有」：REST 一次性回包，页大小正好装满时会误判成
    // 还有下一页；page_of 收到 limit 就把多出来那行丢掉。
    let probe = limit.saturating_add(1);
    let sql = select_table_sql(&cols, db, schema, table, where_sql, orders, probe, offset);
    let reply = submit_keyed(key, p, db, &sql, None)?;
    page_of(p, &reply, cols, limit)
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
    let sql = format!("SELECT COUNT(*) FROM {}{where_part}", qualify(db, schema, table));
    let reply = submit_keyed(key, p, db, &sql, None)?;
    Ok(page_of(p, &reply, Vec::new(), 1)?
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0))
}

/// 表页 / 查询页的统一入口：把页签当前库并进会话参数再提交。
/// 登记表里有这条连接时沿用登记时的认证参数（令牌缓存键一致，不重读私钥）。
fn submit_keyed(
    key: &str,
    p: &Params,
    db: &str,
    sql: &str,
    job: Option<u64>,
) -> Result<Reply, String> {
    let mut params = p.clone();
    if let Some(saved) = SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .cloned()
    {
        params.token = saved.token;
        params.key_path = saved.key_path;
    }
    if !db.trim().is_empty() {
        params.database = db.trim().to_string();
    }
    submit(
        &params,
        sql.trim().trim_end_matches(';'),
        &session_ctx(&params),
        job,
        POLL_WINDOW,
    )
    .map_err(|e| {
        // 传输层失败（连不上 / 超时 / 响应被截）才摘「已探活」标记，让上层
        // `read_retry` 重连再试；服务端答了的 SQL / 权限错误标记要留着。
        if e.starts_with("Snowflake 请求失败") || e.starts_with("读取 Snowflake 响应失败") {
            SESSIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(key);
        }
        e
    })
}

/// 执行一条语句（查询页）。写语句在客户端就拒，见 `query_is_select`。
pub fn execute_stmt(
    key: &str,
    p: &Params,
    db: &str,
    stmt: &str,
    max_rows: usize,
) -> Result<ExecOutcome, String> {
    let trimmed = stmt.trim();
    if !query_is_select(trimmed) {
        return Err(WRITE_DENIED.to_string());
    }
    let reply = submit_keyed(key, p, db, trimmed, None)?;
    outcome(p, &reply, max_rows)
}

/// 语句是不是查询类（SELECT / WITH / SHOW / DESCRIBE / USE / EXPLAIN）。
pub fn query_is_select(stmt: &str) -> bool {
    let head = stmt
        .trim_start_matches(['(', '\n', '\t', ' '])
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        head.as_str(),
        "SELECT" | "WITH" | "SHOW" | "DESCRIBE" | "DESC" | "USE" | "EXPLAIN"
    )
}

fn outcome(p: &Params, reply: &Reply, max_rows: usize) -> Result<ExecOutcome, String> {
    let page = page_of(p, reply, Vec::new(), max_rows)?;
    let message = if page.truncated {
        format!("结果超过 {max_rows} 行，已截断")
    } else {
        format!("{} 行", page.rows.len())
    };
    Ok(ExecOutcome {
        select: Some(page),
        affected: 0,
        message,
    })
}

/// MCP / 单语句后台执行：handle 挂到任务号上，「停止」能真的 cancel。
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
    if !query_is_select(trimmed) {
        return Err(WRITE_DENIED.to_string());
    }
    let reply = submit_keyed(&job.key(), p, db, trimmed, Some(job.id))?;
    detach_handle(job.id);
    outcome(p, &reply, max_rows)
}

// ── 后台脚本执行（查询页「运行」）───────────────────────────────

/// 一次后台任务的取消通道。SQL API 没有可打断的本地句柄：置标志只收住
/// 「语句之间」，正在跑的那条要另发 `POST /api/v2/statements/{handle}/cancel`。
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

    fn key(&self) -> String {
        format!("job-{}", self.id)
    }

    /// 另发一次 cancel 让服务端掐断；要连服务器，可能阻塞，调用方放后台线程。
    pub fn interrupt(&self) {
        let handle = RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.id)
            .cloned();
        let Some(handle) = handle else { return };
        let Ok((token_type, bearer)) = bearer(&self.params) else {
            return;
        };
        let _ = send(
            &self.params,
            &bearer,
            token_type,
            Method::Post,
            &format!("/api/v2/statements/{handle}/cancel"),
            "",
            Some(&Json::Object(serde_json::Map::new())),
            Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)),
            None,
        );
    }

    pub fn cancel(&self) {
        self.request_stop();
        self.interrupt();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// 分配一个后台任务号（尚未挂 statement handle）。
pub fn create_job(p: &Params) -> Job {
    let id = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
    Job {
        id,
        cancel: Arc::new(AtomicBool::new(false)),
        params: p.clone(),
    }
}

/// 逐条执行脚本（每条一次 HTTP 请求），支持「停止」；
/// `continue_on_error=false` 时第一条报错就收手。本档不开写、不支持事务，
/// `tx` 恒是 `None`，原样还回。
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
    for stmt in stmts {
        if job.is_cancelled() {
            cancelled = true;
            break;
        }
        let sw = Instant::now();
        let result = execute_job(job, p, db, stmt, max_rows);
        let failed = result.is_err();
        runs.push(StmtRun {
            elapsed_ms: sw.elapsed().as_millis(),
            result,
        });
        detach_handle(job.id);
        if failed && !continue_on_error {
            break;
        }
    }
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
    use serde_json::json;

    /// 只当密钥学夹具的废钥匙：openssl 现生成，不绑任何账号，也不能拿去连任何库。
    /// 配套指纹是 `openssl rsa -pubout -outform DER | openssl dgst -sha256 -binary
    /// | openssl base64` 的结果，用来验 `spki_from_pkcs1` 拼出来的 DER 与原厂一致。
    const FIXTURE_P8: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCkObak6uhSrg9P
xFHjuZ6PzZwGVc+FAID6MfT88fGza5lzPg1hJbT9ZzVN9/aRCs7i9oekU8XNY4G1
AgFHrr1fcu9jK3/Pzp9C2Az/xi/KYx9mtxqwS6r6GaFQz8uU56ZzuapVK2wEbFCk
4MXQ7vRIzh2rKzOkO6LxDZfWLGr2y2/ZiuLuwL+J3Xb3TXjMQNyvTmYcP2gKUPfw
o9aZ5veUJ5oH/RapXzvvCWLqXeFMwrip2s6JzTdzlvrCLzpvHWA8+OXFNR5GNm/4
YYtHE20IuANuZRShiTrIvAYptuaMz7lQaWdB8HT96wOp6+L+vt1Ae7FP1NFh/Bq8
Mcoq1f1hAgMBAAECggEAAICgaNr9gmmqcHkG8ydswzHZgP2/8tc2xc6GQl8RFpZz
uFn4SCfG44jLxYcD/YMs9qNIedp4zXyea4Eyc340Ru7zlBFrM024MCqoExu3nBw7
TDpPQAAabsLk6uHjXzjfF2hHYOTEgHNrwt42Obn47tdMrmras4qhixtH4kebEqGp
AgG/9nyeQ5/auOKN1jCiRyeBTk0lzNw3CkPi/8DvEc04QkupGABRh/2KSwdfFZIV
YSd8b1W9TRaLgquHh3fc/ssuhiudwQq9fYD64DnqODdWJ9alk6mU/RPAi0/eAcMc
mPtE/+h+FNZsiwOglVy0CGMQBLFcFKZPfir3MAiWgQKBgQDncfK+kwfW2P2hEp1d
FJTOC236nwYS7aV2znat0G7AGq/fVBMXJKs73tAvtWHgucTkRowLAdwiyQagJDPM
fxSLP4wnDmnuIKxW8fNXpdh6LVuDrJqbZoiD7kDVfvazyjwLDIp1AdnpETKFoc/d
kooZR54+7YoWd/1DQW6E8faU4QKBgQC1phQNIMTdKAuPa4zVpo2us+ZtyMwYNDr1
kYGGm56BW5mr+V+IfrzDVGXlfYWjvRUqz0i+u35fZyjaH4iq1q1JIfVSr4oND3Tb
fxgONUDsOdyTiSzMOQ7OFXMEAW38kqCgkUG+s3vO5CmLE9kiM+qHjrh2YVSbs6WU
mRJtPbv4gQKBgQDW3ydqXr6sbJAr9kg6nlz4Xgwg3XqaIB+6CTyNajEoEJ6vTDLd
DaIb12SYpmDUbiOpewWRQozJjrCkBHhCpsi/7qODrxIRjivyHHa7LLGp3GpV+O0g
0TR0p8FxdIo9qMfNyjrRHoLcqqapAe0l3GJxzdfQvF+zNHrg8eJVcv5mgQKBgDRc
57LRG27VOF/jlPmRxY3y9h33oD3p8IURqNDw00Re73GPtWZXgnqcPbNl97w3qX5p
uoKg8dD2n+Qg6vi0YcePLnTjfVw+dGVBweF2oHx4QYmWJX/JgucNb9ZbwyTn773Z
oaYjfzEovIEG+7TMWnMxRSN68zTfGIA5kAJFpYYBAoGAMUKAi7Zp8Mkwusm598rF
kl4p7wkbe6avq6w6H3DW43g3T6A1d2qzPf9zstQAHwrdbEfwRcm+fxYc3pfA/k0c
PrXG+PNhWFNTmT/xINANbc4t9CCWPR26qBYVDyf05Eg5FH/ih6SoePBwOeNQPI5t
wFgfmCpsprday+8RoX1m74I=
-----END PRIVATE KEY-----
"#;
    const FIXTURE_FP: &str = "SHA256:kMlwMKVSPgllpHVxftUwJLPd4cc0lJw+Y2dlaNbTY14=";

    fn params(account: &str) -> Params {
        Params {
            account: account.into(),
            port: 0,
            user: "john".into(),
            token: String::new(),
            key_path: String::new(),
            warehouse: String::new(),
            role: String::new(),
            database: String::new(),
        }
    }

    fn fixture_key() -> (Vec<u8>, Vec<u8>) {
        let der = pkcs8_from_pem(FIXTURE_P8).expect("夹具私钥要能解");
        let key = ring::signature::RsaKeyPair::from_pkcs8(&der).expect("夹具要能被 ring 吃下");
        (der, key.public().as_ref().to_vec())
    }

    #[test]
    fn base_url_matrix() {
        // 裸账号标识符：拼官方域（老式区域账号的点正是主机名一部分，拼在中间）
        assert_eq!(params("xy12345").base(), "https://xy12345.snowflakecomputing.com:443");
        assert_eq!(params("org-acc").base(), "https://org-acc.snowflakecomputing.com:443");
        assert_eq!(
            params("acc.eu-central-1").base(),
            "https://acc.eu-central-1.snowflakecomputing.com:443"
        );
        assert_eq!(
            params("xy12345.eu-central-1.aws").base(),
            "https://xy12345.eu-central-1.aws.snowflakecomputing.com:443"
        );
        // 已是主机名：含 snowflakecomputing 任意后缀（中国档 .cn / GovCloud /
        // PrivateLink）一律原样过，绝不能再拼 .com
        assert_eq!(
            params("acc.snowflakecomputing.cn").base(),
            "https://acc.snowflakecomputing.cn:443"
        );
        assert_eq!(
            params("acc.us-gov-west-1.snowflakecomputing.com").base(),
            "https://acc.us-gov-west-1.snowflakecomputing.com:443"
        );
        assert_eq!(
            params("acc.aws.privatelink.snowflakecomputing.com").base(),
            "https://acc.aws.privatelink.snowflakecomputing.com:443"
        );
        assert_eq!(
            params("https://privatelink.snowflakecomputing.com/").base(),
            "https://privatelink.snowflakecomputing.com:443"
        );
        // 显式写了协议头就尊重协议：http 不悄悄抬成 https（本地夹具 / 私有网关），
        // URL 里自带端口照用
        assert_eq!(params("http://127.0.0.1:8080").base(), "http://127.0.0.1:8080");
        assert_eq!(
            params("https://gw.corp.internal:8443").base(),
            "https://gw.corp.internal:8443"
        );
        // port 字段优先于协议默认口（私有网关 / 代理）
        let mut p = params("org-acct");
        p.port = 8443;
        assert_eq!(p.base(), "https://org-acct.snowflakecomputing.com:8443");
    }

    #[test]
    fn jwt_account_drops_region_and_uppercases() {
        // 官方文档：带点的账号标识符会让 JWT 失效，区域段必须刨掉
        assert_eq!(params("xy12345").jwt_account(), "XY12345");
        assert_eq!(params("xy12345.eu-central-1.aws").jwt_account(), "XY12345");
        assert_eq!(
            params("https://xy12345.snowflakecomputing.com").jwt_account(),
            "XY12345"
        );
        // 组织-账号连字符是本体的组成部分，不能当分隔符
        assert_eq!(params("org-acct").jwt_account(), "ORG-ACCT");
        // 非 .com 后缀（中国档）与 privatelink 也要剥干净，iss 不能带域尾巴
        assert_eq!(params("acc.snowflakecomputing.cn").jwt_account(), "ACC");
        assert_eq!(
            params("acc.aws.privatelink.snowflakecomputing.com").jwt_account(),
            "ACC"
        );
    }

    #[test]
    fn unusable_pem_is_refused_rather_than_degraded() {
        // 带口令的私钥不解密：报出去让用户转格式，不静默失败
        let enc = FIXTURE_P8.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY");
        assert!(pkcs8_from_pem(&enc).unwrap_err().contains("openssl"));
        assert!(pkcs8_from_pem("not a key at all").unwrap_err().contains("BEGIN PRIVATE KEY"));
        let cut = FIXTURE_P8.replace("-----END PRIVATE KEY-----", "");
        assert!(pkcs8_from_pem(&cut).unwrap_err().contains("END PRIVATE KEY"));
        let bogus = "-----BEGIN PRIVATE KEY-----\n@@@not-base64@@@\n-----END PRIVATE KEY-----";
        assert!(pkcs8_from_pem(bogus).unwrap_err().contains("base64"));
    }

    #[test]
    fn spki_and_fingerprint_match_openssl() {
        let (_, pkcs1) = fixture_key();
        let spki = spki_from_pkcs1(&pkcs1);
        // 2048 位钥匙的 SPKI 头部：SEQUENCE(290) + rsaEncryption AlgorithmIdentifier
        assert_eq!(
            &spki[..14],
            &[
                0x30, 0x82, 0x01, 0x22, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d
            ]
        );
        // 长形式长度字段走的是 0x80|字节数：BIT STRING 在 PKCS#1 前 4 字节
        let off = spki.len() - pkcs1.len();
        assert_eq!(spki[off - 5], 0x03);
        assert_eq!(&spki[off - 4..off - 1], &[0x82, 0x01, 0x0f]);
        assert_eq!(spki[off - 1], 0x00, "BIT STRING 首字节是未使用位");
        assert_eq!(&spki[off..], &pkcs1[..]);
        // 这一条同时验长度写法与摘要口径：与 DESCRIBE USER 的 RSA_PUBLIC_KEY_FP 对齐
        assert_eq!(public_key_fp(&spki), FIXTURE_FP);
    }

    #[test]
    fn jwt_carries_issuer_subject_and_a_real_signature() {
        let (der, pkcs1) = fixture_key();
        let fp = public_key_fp(&spki_from_pkcs1(&pkcs1));
        let jwt = make_jwt("xy12345", "john", &der, &fp, 1_700_000_000).expect("签得出");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Json = serde_json::from_slice(&b64.decode(parts[0]).unwrap()).unwrap();
        let payload: Json = serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(payload["sub"], "XY12345.JOHN");
        assert_eq!(payload["iss"], format!("XY12345.JOHN.{fp}"));
        assert_eq!(payload["iat"], 1_700_000_000);
        assert_eq!(payload["exp"].as_i64().unwrap() - payload["iat"].as_i64().unwrap(), JWT_TTL_SECS);
        // 签名不是摆设：拿公钥真验一遍，签错内容就红
        let msg = format!("{}.{}", parts[0], parts[1]);
        let sig = b64.decode(parts[2]).unwrap();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            &pkcs1,
        )
        .verify(msg.as_bytes(), &sig)
        .expect("JWT 签名要能用公钥验过");
        // 宿主写法不止一种：区域后缀要在 Params::jwt_account() 那层剥掉，
        // 否则 iss 带点号服务端必拒（d00103 就长这样）
        let p = params("xy12345.eu-central-1.aws");
        let regionless = make_jwt(&p.jwt_account(), "JOHN", &der, &fp, 1_700_000_000).unwrap();
        assert_eq!(
            regionless.split('.').nth(1),
            jwt.split('.').nth(1),
            "带区域的连接串和裸账号要签出同一个 payload"
        );
    }

    #[test]
    fn bearer_needs_one_of_the_two_credentials() {
        // 两个都没填：说清楚缺什么，而不是后面 HTTP 401
        let e = bearer(&params("xy12345")).unwrap_err();
        assert!(e.contains("私钥") && e.contains("令牌"), "{e}");
        // 只填私钥路径不填用户：JWT 的 issuer 拼不出来
        let mut p = params("xy12345");
        p.user.clear();
        p.key_path = "C:\\keys\\rsakey.p8".into();
        assert!(bearer(&p).unwrap_err().contains("用户名"));
        // 令牌模式不需要用户名也不读盘
        let mut p = params("xy12345");
        p.token = "pat-xyz".into();
        let (kind, got) = bearer(&p).unwrap();
        assert_eq!(kind, "PROGRAMMATIC_ACCESS_TOKEN");
        assert_eq!(got, "pat-xyz");
    }

    #[test]
    fn token_type_header_matches_credential_kind() {
        // PAT：不透明字母串，没有点分段
        assert_eq!(token_type_for("pat-xyz"), "PROGRAMMATIC_ACCESS_TOKEN");
        // OAuth 访问令牌：JWT 三段结构
        assert_eq!(token_type_for("eyJhbGciOi.eyJzdWIiOi0.c2ln"), "OAUTH");
        // 密钥对模式固定 KEYPAIR_JWT（含私钥能签出真令牌、缓存复用）
        let dir = std::env::temp_dir().join(format!("daro-sf-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("rsakey.p8");
        std::fs::write(&key, FIXTURE_P8).unwrap();
        let mut p = params("xy12345");
        p.key_path = key.to_string_lossy().to_string();
        let (kind, jwt) = bearer(&p).unwrap();
        assert_eq!(kind, "KEYPAIR_JWT");
        let payload: Json = {
            let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            let seg = jwt.split('.').nth(1).unwrap();
            serde_json::from_slice(&b64.decode(seg).unwrap()).unwrap()
        };
        assert_eq!(payload["sub"], "XY12345.JOHN");
        assert!(payload["iss"].as_str().unwrap().starts_with("XY12345.JOHN.SHA256:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_and_timestamps_render_like_other_engines() {
        let cols = vec![
            ColMeta::new("B", "VARBINARY", false),
            ColMeta::new("T", "TIMESTAMP_TZ", false),
            ColMeta::new("N", "VARCHAR", false),
        ];
        // BINARY 回 base64 → 与 SQL Server 档同款 `0x` 大写十六进制；
        // TIMESTAMP_TZ 归一；空串还是空串，不能混成 NULL
        let row = json!(["3q2+7w==", "2024-01-31T10:00:00.123Z", ""]);
        assert_eq!(
            row_cells_typed(&row, &cols),
            vec!["0xDEADBEEF", "2024-01-31 10:00:00.123 +00:00", ""]
        );
        assert_eq!(
            row_cells_typed(&json!([null, null, null]), &cols),
            vec![NULL_TEXT, NULL_TEXT, NULL_TEXT]
        );
        // 对象行也走同一渲染
        assert_eq!(
            row_cells_typed(&json!({ "B": "AAEC" }), &cols)[0],
            "0x000102"
        );
        // 偏移写法不止一种：+0800 / +08 / 负偏移都要落成 ±HH:MM
        assert_eq!(norm_ts("2024-05-01T12:00:00+0800"), "2024-05-01 12:00:00 +08:00");
        assert_eq!(norm_ts("2024-05-01 12:00:00.75 -05:00"), "2024-05-01 12:00:00.75 -05:00");
        assert_eq!(norm_ts("2024-05-01T12:00:00-0500"), "2024-05-01 12:00:00 -05:00");
        // 不像时间戳的原样进网格（服务端哪天改文案不至于被裁半截）
        assert_eq!(norm_ts("n/a"), "n/a");
        // 解不出 base64 不硬编，原样给出去
        assert_eq!(binary_hex("不是base64!"), "不是base64!");
        assert_eq!(binary_hex(""), "");
    }

    #[test]
    fn session_ctx_omits_unset_defaults() {
        // 空着就不发，让服务端用用户的 DEFAULT_*；发错默认值会盖掉账号配置
        assert_eq!(session_ctx(&params("a")), json!({}));
        let mut p = params("a");
        p.database = " ANALYTICS ".into();
        p.warehouse = "WH_XS".into();
        assert_eq!(session_ctx(&p), json!({ "database": "ANALYTICS", "warehouse": "WH_XS" }));
    }

    #[test]
    fn rowtype_maps_to_grid_types() {
        let col = |j: Json| column_of(&j);
        let d = col(json!({ "name": "AMT", "type": "FIXED", "precision": 12, "scale": 2 }));
        assert_eq!((d.name.as_str(), d.ty.as_str(), d.numeric), ("AMT", "DECIMAL(12,2)", true));
        assert_eq!(col(json!({ "name": "N", "type": "FIXED", "precision": 9, "scale": 0 })).ty, "INT");
        assert_eq!(col(json!({ "name": "N", "type": "FIXED", "precision": 18, "scale": 0 })).ty, "BIGINT");
        // 超 18 位精度落回 DECIMAL(38,0)，不能显示成 BIGINT 骗人
        assert_eq!(col(json!({ "name": "N", "type": "FIXED" })).ty, "DECIMAL(38,0)");
        assert_eq!(col(json!({ "name": "R", "type": "REAL" })).ty, "FLOAT");
        assert_eq!(col(json!({ "name": "S", "type": "TEXT" })).ty, "VARCHAR");
        let dt = col(json!({ "name": "D", "type": "DATE" }));
        assert!(!dt.numeric);
        // 只读档：每列 writable 恒 false，网格据此灰掉编辑入口
        assert!(!d.writable && !dt.writable);
    }

    #[test]
    fn null_and_empty_string_stay_distinct() {
        let names: Vec<String> = vec!["A".into(), "B".into(), "C".into()];
        // 默认形态：行是值数组
        let row = json!(["x", null, ""]);
        assert_eq!(row_cells(&row, &names), vec!["x", NULL_TEXT, ""]);
        // 少给的位置补 NULL，不能串到上一列
        assert_eq!(row_cells(&json!(["x"]), &names), vec!["x", NULL_TEXT, NULL_TEXT]);
        // 官方也允许按列名给对象（非 jsonv2 格式），两种都要吃
        assert_eq!(
            row_cells(&json!({ "A": 1, "b": 2.5 }), &names),
            vec!["1", "2.5", NULL_TEXT]
        );
        // 数字 / 布尔回包（协议上是字符串，但夹具要覆盖兜底分支）
        assert_eq!(value_text(&json!(true)), "true");
        assert_eq!(value_text(&Json::Null), NULL_TEXT);
        assert_eq!(row_cells(&json!("scalar"), &names), vec![NULL_TEXT; 3]);
    }

    #[test]
    fn qualified_names_are_three_parts() {
        assert_eq!(qualify("analytics", "public", "Orders"), "\"analytics\".\"public\".\"Orders\"");
        // 模式空兜 PUBLIC；库空退两段（补全 / 跨库场景）
        assert_eq!(qualify("db", "  ", "t"), "\"db\".\"PUBLIC\".\"t\"");
        assert_eq!(qualify("", "PUBLIC", "t"), "\"PUBLIC\".\"t\"");
        // 引号里的双引号要双写，否则名字里带 " 就能拼出越界语句
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(
            qualify("db", "sch\"y", "t"),
            "\"db\".\"sch\"\"y\".\"t\""
        );
    }

    #[test]
    fn paging_sql_caps_rows_not_offsets() {
        let cols = vec![ColMeta::new("ID", "INT", true), ColMeta::new("名字", "VARCHAR", false)];
        // 形参顺序与其它档一致：limit 在前、offset 在后
        let sql = select_table_sql(
            &cols,
            "db",
            "public",
            "T",
            Some("\"ID\" > 10"),
            &[("ID".to_string(), true), ("名字".to_string(), false)],
            500,
            0,
        );
        assert_eq!(
            sql,
            "SELECT \"ID\", \"名字\" FROM \"db\".\"public\".\"T\" WHERE \"ID\" > 10 \
             ORDER BY \"ID\" ASC, \"名字\" DESC LIMIT 500 OFFSET 0"
        );
        // 首页偏移必须原样是 0：把 offset 夹到 ≥1 会让第一页白白跳过一行
        assert!(select_table_sql(&[], "d", "p", "t", None, &[], 10, 0).ends_with("LIMIT 10 OFFSET 0"));
        assert!(select_table_sql(&[], "d", "p", "t", None, &[], 10, 5000).ends_with("LIMIT 10 OFFSET 5000"));
        // 行数是前端能传来的野值（0 / 巨大）时要夹进服务端接受的范围
        assert!(select_table_sql(&[], "d", "p", "t", None, &[], 0, 10).ends_with("LIMIT 1 OFFSET 10"));
        assert!(select_table_sql(&[], "d", "p", "t", None, &[], usize::MAX, 0)
            .ends_with(&format!("LIMIT {QUERY_ROW_LIMIT} OFFSET 0")));
        // 没目录列形时退化成 SELECT *，不能发空列表
        assert!(select_table_sql(&[], "d", "p", "t", None, &[], 10, 0).starts_with("SELECT * FROM"));
    }

    #[test]
    fn show_columns_type_text_keeps_precision() {
        let m = map_column("AMT", "NUMBER(38,2)", Some(38), Some(2));
        assert_eq!((m.ty.as_str(), m.numeric), ("DECIMAL(38,2)", true));
        // 标度 0 就照原样，别写成 DECIMAL(38,)
        let n = map_column("N", "number", Some(38), Some(0));
        assert_eq!((n.ty.as_str(), n.numeric), ("NUMBER", true));
        let s = map_column("S", "VARCHAR(16777216)", None, None);
        assert_eq!((s.ty.as_str(), s.numeric), ("VARCHAR", false));
        assert!(!s.writable);
    }

    #[test]
    fn write_statements_are_refused_before_any_request() {
        for ok in ["select 1", "  (SELECT 1)", "WITH t AS (SELECT 1) SELECT * FROM t", "SHOW DATABASES", "describe t", "desc t", "use d", "explain select 1"] {
            assert!(query_is_select(ok), "{ok} 应放行");
        }
        for bad in ["insert into t values (1)", "UPDATE t SET a=1", "delete from t", "CREATE TABLE t(a int)", "drop table t", "MERGE INTO t", "truncate t", "grant select on t to r", ""] {
            assert!(!query_is_select(bad), "{bad} 应拦下");
        }
        // 拦在发请求之前：空账号也走不到 HTTP，报的是只读门文案
        let e = execute_stmt("k", &params(""), "", "DROP TABLE t", 10).unwrap_err();
        assert_eq!(e, WRITE_DENIED);
        let job = create_job(&params(""));
        assert_eq!(execute_job(&job, &params(""), "", "TRUNCATE t", 10).unwrap_err(), WRITE_DENIED);
    }

    #[test]
    fn stop_flag_ends_a_script_without_more_requests() {
        // 参数全空：真发请求就会走 DNS / 连接失败，跑不出 cancelled
        let job = create_job(&params(""));
        job.request_stop();
        let (run, tx) = run_script(
            &job,
            &params(""),
            "",
            &["SELECT 1".to_string(), "SELECT 2".to_string()],
            10,
            true,
            None,
        );
        assert!(run.cancelled, "置了停止标志要标成取消，不能算跑完");
        assert!(run.runs.is_empty(), "停止后一条都不该发");
        assert!(tx.is_none(), "本档不开事务");
        // 未取消的任务号互不相同（cancel 通道按它找 handle）
        assert_ne!(create_job(&params("")).id, job.id);
    }

    #[test]
    fn handle_registration_is_scoped_per_job() {
        let job = create_job(&params("acct"));
        attach_handle(job.id, "01a2b3");
        assert_eq!(
            RUNNING.lock().unwrap().get(&job.id).map(String::as_str),
            Some("01a2b3")
        );
        job.interrupt(); // 没网也只是不发出去，不能 panic
        detach_handle(job.id);
        assert!(!RUNNING.lock().unwrap().contains_key(&job.id));
    }

    // ── 本地假服务端：REST 路径的回归全靠它（本机没有可达账号，真机测试挂 ignore）──
    //
    // std TcpListener 起在 127.0.0.1:0，按「METHOD path（不含 query）」查路由表回
    // 罐头响应；同一 URL 反复问就按顺序吐，吐剩最后一条就重复它（轮询天然收敛）。
    // 每个请求记「请求行 + Authorization + 令牌类型头」供断言。
    #[derive(Clone)]
    struct Resp {
        status: u16,
        body: String,
        retry_after: Option<u64>,
    }

    impl Resp {
        fn json(status: u16, body: Json) -> Self {
            Self { status, body: body.to_string(), retry_after: None }
        }
        fn with_retry(mut self, secs: u64) -> Self {
            self.retry_after = Some(secs);
            self
        }
    }

    fn bind_mock() -> (std::net::TcpListener, u16) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("夹具要能监听回环端口");
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// 起假服务端并返回一套指向它的 PAT 参数 + 请求日志。
    fn start_mock(
        listener: std::net::TcpListener,
        routes: Vec<(&str, Vec<Resp>)>,
    ) -> (Params, Arc<Mutex<Vec<String>>>) {
        use std::collections::VecDeque;
        use std::io::{Read, Write};
        let table: Arc<Mutex<HashMap<String, VecDeque<Resp>>>> = Arc::new(Mutex::new(
            routes.into_iter().map(|(k, v)| (k.to_string(), v.into())).collect(),
        ));
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let port = listener.local_addr().unwrap().port();
        let (tlog, ttable) = (log.clone(), table.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut sock) = stream else { continue };
                // 逐字节读到头块空行（测试请求都很小，不追求性能）
                let mut buf: Vec<u8> = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    if sock.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    buf.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let mut lines = head.lines();
                let Some(request_line) = lines.next() else { continue };
                let mut parts = request_line.split_whitespace();
                let (Some(method), Some(target)) = (parts.next(), parts.next()) else { continue };
                let path = target.split('?').next().unwrap_or("").to_string();
                let mut clen = 0usize;
                let mut auth = String::new();
                let mut ttype = String::new();
                for l in lines {
                    let Some((k, v)) = l.split_once(':') else { continue };
                    match k.trim().to_ascii_lowercase().as_str() {
                        "content-length" => clen = v.trim().parse().unwrap_or(0),
                        "authorization" => auth = v.trim().to_string(),
                        "x-snowflake-authorization-token-type" => ttype = v.trim().to_string(),
                        _ => {}
                    }
                }
                let mut body_left = clen;
                let mut sink = [0u8; 4096];
                while body_left > 0 {
                    let n = sock.read(&mut sink).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body_left -= n;
                }
                tlog.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{method} {target}|{auth}|{ttype}"));
                let reply = ttable
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&format!("{method} {path}"))
                    .and_then(|q| if q.len() > 1 { q.pop_front() } else { q.front().cloned() });
                let out = match reply {
                    Some(r) => {
                        let mut raw = format!(
                            "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                            r.status,
                            r.body.len()
                        );
                        if let Some(s) = r.retry_after {
                            raw.push_str(&format!("Retry-After: {s}\r\n"));
                        }
                        raw.push_str("\r\n");
                        format!("{raw}{}", r.body)
                    }
                    None => "HTTP/1.1 404 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = sock.write_all(out.as_bytes());
                let _ = sock.flush();
            }
        });
        let mut p = params(&format!("http://127.0.0.1:{port}"));
        p.token = "pat-mock".into();
        (p, log)
    }

    fn rt() -> Json {
        json!([
            {"name": "ID", "type": "FIXED", "precision": 9, "scale": 0},
            {"name": "NM", "type": "TEXT"}
        ])
    }

    #[test]
    fn mock_assembles_inline_and_partition_urls() {
        // 分区 0 inline 随主文档，分区 1 挂在带签名的绝对 URL 上：必须跟完，
        // 且签名参数原样保留（多发一个查询参数对象存储就 403）
        let (l, port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(200, json!({
                        "statementHandle": "h1",
                        "resultSetMetaData": {
                            "rowType": rt(),
                            "format": "jsonv2",
                            "partitionInfo": [
                                {"index": 0, "rowCount": 2},
                                {"index": 1, "rowCount": 2, "url": format!("http://127.0.0.1:{port}/p1?sig=S1&expires=99")}
                            ]
                        },
                        "data": [[1, "a"], [2, "b"]]
                    }))],
                ),
                (
                    "GET /p1",
                    vec![Resp::json(200, json!({"data": [[3, "c"], [4, "d"]]}))],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        assert_eq!(
            page.rows,
            vec![
                vec!["1".to_string(), "a".to_string()],
                vec!["2".to_string(), "b".to_string()],
                vec!["3".to_string(), "c".to_string()],
                vec!["4".to_string(), "d".to_string()],
            ]
        );
        let log = log.lock().unwrap();
        let hit = log.iter().find(|r| r.starts_with("GET /p1")).expect("分区 URL 要发 GET");
        assert!(hit.contains("sig=S1&expires=99"), "签名参数必须原样: {hit}");
        assert!(!hit.contains("requestId"), "签名 URL 不能加 requestId: {hit}");
        assert!(hit.contains("|Bearer pat-mock|PROGRAMMATIC_ACCESS_TOKEN"), "{hit}");
    }

    #[test]
    fn mock_result_url_indirection_carries_rowtype_and_data() {
        // 首包只给元数据 + resultUrl，rowType 与 data 都在 resultUrl 后面：
        // 列形要改从 resultUrl 文档取，不能再报 0 行
        let (l, port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(200, json!({
                        "statementHandle": "h2",
                        "resultUrl": format!("http://127.0.0.1:{port}/main.json?token=TK"),
                        "resultSetMetaData": {"partitionInfo": [{"index": 0, "rowCount": 3}]}
                    }))],
                ),
                (
                    "GET /main.json",
                    vec![Resp::json(200, json!({
                        "resultSetMetaData": {"rowType": rt(), "format": "jsonv2"},
                        "data": [[1, "x"], [2, null], [3, ""]]
                    }))],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        assert_eq!(page.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["ID", "NM"]);
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[1][1], NULL_TEXT, "JSON null 才是 SQL NULL");
        assert_eq!(page.rows[2][1], "", "空串是真空串");
        let hit = log.lock().unwrap().iter().find(|r| r.starts_with("GET /main.json")).unwrap().clone();
        assert!(hit.contains("token=TK") && !hit.contains("requestId"), "{hit}");
    }

    #[test]
    fn mock_follows_next_partition_chain() {
        // 分区被拆成多段文件：part.url → nextPartition → nextPartition 一路跟到链断
        let (l, port) = bind_mock();
        let u = |name: &str, sig: &str| format!("http://127.0.0.1:{port}/{name}?sig={sig}");
        let (p, _log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(200, json!({
                        "statementHandle": "h3",
                        "resultUrl": u("main", "M"),
                    }))],
                ),
                (
                    "GET /main",
                    vec![Resp::json(200, json!({
                        "resultSetMetaData": {"rowType": rt(), "partitionInfo": [
                            {"index": 0, "rowCount": 3, "url": u("a", "A")},
                            {"index": 1, "rowCount": 1, "url": u("b", "B")}
                        ]},
                        "data": null
                    }))],
                ),
                (
                    "GET /a",
                    vec![Resp::json(200, json!({"data": [[1, "p0"]], "nextPartition": u("a2", "A2")}))],
                ),
                (
                    "GET /a2",
                    vec![Resp::json(200, json!({"data": [[2, "p0b"]], "nextPartition": u("a3", "A3")}))],
                ),
                (
                    "GET /a3",
                    vec![Resp::json(200, json!({"data": [[3, "p0c"]]}))],
                ),
                (
                    "GET /b",
                    vec![Resp::json(200, json!({"data": [[4, "p1"]]}))],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        let nm: Vec<&str> = page.rows.iter().map(|r| r[1].as_str()).collect();
        assert_eq!(nm, vec!["p0", "p0b", "p0c", "p1"], "分区 0 没 inline 也要按 url 取，链要跟完");
    }

    #[test]
    fn mock_202_polls_until_done_then_fetches_result_url() {
        // 超过 STATEMENT_TIMEOUT 的慢查询：202 → 轮询 202 → 轮询 200 → resultUrl。
        // 修复前这里会把 202 回包直接当结果集渲染成 0 行。
        let (l, port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(202, json!({
                        "statementHandle": "async1",
                        "statementStatusUrl": "/api/v2/statements/async1",
                        "resultUrl": format!("http://127.0.0.1:{port}/done.json")
                    }))],
                ),
                (
                    "GET /api/v2/statements/async1",
                    vec![
                        Resp::json(202, json!({"message": "Statement is running"})),
                        Resp::json(200, json!({"statementHandle": "async1", "queryResultFormat": "jsonv2"})),
                    ],
                ),
                (
                    "GET /done.json",
                    vec![Resp::json(200, json!({
                        "resultSetMetaData": {"rowType": rt()},
                        "data": [[7, "slow"]]
                    }))],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        assert_eq!(reply.status, 200);
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        assert_eq!(page.rows, vec![vec!["7".to_string(), "slow".to_string()]]);
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|r| r.starts_with("GET /api/v2/statements/async1")).count(), 2);
        assert!(log.iter().all(|r| !r.starts_with("GET /api/v2/statements/async1") || r.contains("running=true")));
        // 终包没带 resultUrl 时，202 阶段给的要合并进来（resultUrl 间接层在这条链上）
        assert!(log.iter().any(|r| r.starts_with("GET /done.json")));
    }

    #[test]
    fn mock_legacy_partition_by_handle_still_works() {
        // 老式 partitionInfo 不给 url：按 statementHandle + partition=N 补取
        let (l, _port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(200, json!({
                        "statementHandle": "h4",
                        "resultSetMetaData": {"rowType": rt(), "partitionInfo": [
                            {"index": 0, "rowCount": 1},
                            {"index": 1, "rowCount": 1}
                        ]},
                        "data": [[1, "a"]]
                    }))],
                ),
                (
                    "GET /api/v2/statements/h4",
                    vec![Resp::json(200, json!({"data": [[2, "b"]]}))],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        assert_eq!(page.rows.len(), 2);
        let hit = log.lock().unwrap().iter().find(|r| r.starts_with("GET /api/v2/statements/h4")).unwrap().clone();
        assert!(hit.contains("partition=1"), "{hit}");
    }

    #[test]
    fn mock_stale_urls_report_expiry_not_generic_failure() {
        // 过期的 resultUrl 与过期的 statement 都要单独文案（含 404 与「过期」），
        // 不能混成一句「查询失败」
        let (l, port) = bind_mock();
        let (p, _log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![Resp::json(200, json!({
                        "statementHandle": "h5",
                        "resultUrl": format!("http://127.0.0.1:{port}/gone.json")
                    }))],
                ),
                ("GET /gone.json", vec![Resp::json(404, json!({"code": "090001", "message": "file not found"}))]),
                ("GET /api/v2/statements/stale", vec![Resp::json(404, json!({"message": "no such statement"}))]),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let e = page_of(&p, &reply, Vec::new(), 5000).unwrap_err();
        assert!(e.contains("404") && e.contains("过期") && e.contains("重新执行"), "{e}");

        let started = Reply {
            status: 202,
            body: json!({"statementHandle": "stale", "statementStatusUrl": "/api/v2/statements/stale"}),
            retry_after: None,
        };
        let e = poll(&p, "PROGRAMMATIC_ACCESS_TOKEN", "pat-mock", &started, None, Duration::from_secs(5)).unwrap_err();
        assert!(e.contains("404") && e.contains("过期"), "{e}");
    }

    #[test]
    fn mock_429_and_5xx_retry_with_backoff_and_same_request_id() {
        // 提交：429 带 Retry-After 后重发，requestId 保持不变（服务端按它去重，
        // 语句不会被跑两遍）；状态轮询：429 不算失败也不算完成，退避后继续问
        let (l, _port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![
                (
                    "POST /api/v2/statements",
                    vec![
                        Resp::json(429, json!({"message": "too many requests"})).with_retry(0),
                        Resp::json(200, json!({
                            "statementHandle": "h6",
                            "resultSetMetaData": {"rowType": rt()},
                            "data": [[1, "ok"]]
                        })),
                    ],
                ),
                (
                    "GET /api/v2/statements/h6",
                    vec![
                        Resp::json(503, json!({"message": "gateway hiccup"})),
                        Resp::json(200, json!({"data": []})),
                    ],
                ),
            ],
        );
        let reply = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap();
        let page = page_of(&p, &reply, Vec::new(), 5000).unwrap();
        assert_eq!(page.rows.len(), 1);
        let log = log.lock().unwrap();
        let posts: Vec<&String> = log.iter().filter(|r| r.starts_with("POST ")).collect();
        assert_eq!(posts.len(), 2, "429 后要重试一次");
        let rid = |s: &str| s.split("requestId=").nth(1).unwrap_or("").split('&').next().unwrap_or("").to_string();
        assert_eq!(rid(&posts[0]), rid(&posts[1]), "重试必须复用同一 requestId");
    }

    #[test]
    fn mock_auth_failure_is_readable() {
        // 401 要报「拒绝认证 + 怎么查」，并带上服务端的 code/message
        let (l, _port) = bind_mock();
        let (p, _log) = start_mock(
            l,
            vec![(
                "POST /api/v2/statements",
                vec![Resp::json(401, json!({
                    "code": "390104",
                    "message": "User authentication token is invalid.",
                    "sqlState": "01000"
                }))],
            )],
        );
        let e = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap_err();
        assert!(e.contains("拒绝认证"), "{e}");
        assert!(e.contains("390104") && e.contains("01000"), "vendor code / SQLSTATE 都要拼出去: {e}");
        assert!(e.contains("invalid"), "服务端原文要留着: {e}");
    }

    #[test]
    fn mock_error_body_on_exec_failure_keeps_sqlstate() {
        // 语句语义错误（400）：不走重试，SQLSTATE + code 直接给到用户
        let (l, _port) = bind_mock();
        let (p, log) = start_mock(
            l,
            vec![(
                "POST /api/v2/statements",
                vec![Resp::json(400, json!({
                    "code": "000606",
                    "message": "No active warehouse selected in the current session.",
                    "sqlState": "07001"
                }))],
            )],
        );
        let e = submit(&p, "SELECT 1", &json!({}), None, POLL_WINDOW).unwrap_err();
        assert!(e.contains("000606") && e.contains("07001") && e.contains("warehouse"), "{e}");
        assert_eq!(log.lock().unwrap().iter().filter(|r| r.starts_with("POST ")).count(), 1, "语义错误不能重试");
    }

    // ── 真机回归：本机没有可达的 Snowflake 账号，默认不跑 ──────────
    // 跑法：设好环境变量后 `cargo test -- --ignored snowflake_live`
    fn live_params() -> Option<Params> {
        let account = std::env::var("DARO_SF_ACCOUNT").ok()?;
        let user = std::env::var("DARO_SF_USER").ok()?;
        let mut p = params(&account);
        p.user = user;
        p.warehouse = std::env::var("DARO_SF_WAREHOUSE").unwrap_or_default();
        p.role = std::env::var("DARO_SF_ROLE").unwrap_or_default();
        p.database = std::env::var("DARO_SF_DATABASE").unwrap_or_default();
        if let Ok(token) = std::env::var("DARO_SF_TOKEN") {
            p.token = token;
        } else {
            p.key_path = std::env::var("DARO_SF_KEY").ok()?;
        }
        Some(p)
    }

    #[test]
    #[ignore = "需要真 Snowflake 账号（DARO_SF_*）"]
    fn snowflake_live_probe_and_catalog() {
        let Some(p) = live_params() else {
            // 与其余档的夹具用例同口径：没配账号就明说并跳过，别让一次
            // `--ignored` 回归因为缺凭据变红（客户端写拒已由单测覆盖）。
            eprintln!("跳过：没配 DARO_SF_ACCOUNT / DARO_SF_USER / DARO_SF_KEY|DARO_SF_TOKEN");
            return;
        };
        probe(&p).expect("探活（SHOW WAREHOUSES）应成功");
        let dbs = try_list_databases(&p).expect("库清单");
        assert!(!dbs.is_empty(), "账号里至少该有一个库");
        let db = if p.database.trim().is_empty() {
            dbs[0].clone()
        } else {
            p.database.clone()
        };
        let schemas = try_list_schemas(&p, &db).expect("模式清单");
        assert!(schemas.iter().any(|s| s.eq_ignore_ascii_case("PUBLIC")), "{schemas:?}");
        // SELECT 要仓库：没配就只验目录，配了就把一页真取回来
        if !p.warehouse.trim().is_empty() {
            let page = select_table(&p.account, &p, &db, "PUBLIC", "DUAL", None, &[], 0, 10);
            let page = page.expect("SHOW/DUAL 取数应成功");
            assert!(!page.columns.is_empty() || page.rows.is_empty());
        }
    }

    #[test]
    #[ignore = "需要真 Snowflake 账号（DARO_SF_*）"]
    fn snowflake_live_write_is_denied() {
        let Some(p) = live_params() else {
            eprintln!("跳过：没配 DARO_SF_ACCOUNT / DARO_SF_USER / DARO_SF_KEY|DARO_SF_TOKEN");
            return;
        };
        let e = execute_stmt(&p.account, &p, &p.database, "CREATE TABLE daro_probe_t (a int)", 10)
            .unwrap_err();
        assert_eq!(e, WRITE_DENIED, "写语句必须拦在客户端");
    }
}
