//! UI 与真库驱动之间的分发层：页签 / 树只说「哪条连接的哪个库（哪个模式）」，
//! 走 SQLite 还是 PostgreSQL 在这里一次判定，免得每个取数、写回点都方言判断。
//!
//! 没有真驱动的引擎不从这里过：UI 保留各自的物化数据分支，`Target::of`
//! 对这些引擎返回 None（Redis 是键值库，走自己的 KV 页签，也不进 Target）。
//!
//! 各引擎的「库 / 模式」含义不同，落点形状也不同：
//! - SQLite：一个文件一条连接，库名是 `main` / ATTACH 进来的名字，没有模式层
//! - PostgreSQL：一条连接只看得见自己那个库，所以每个库各是一份连接；
//!   对象再由模式限定
//! - SQL Server：一条连接看全部库，取数走三段 `[库].[模式].[表]`
//! - MongoDB：一条连接看全部库，库下面直接是集合 / 视图

use crate::catalog;
use crate::db_types::{ColMeta, ExecOutcome, GridChanges, ScriptRun, SelectPage};
use crate::mock::{Connection, DbKind};
use crate::{
    access_driver, clickhouse_driver, mongo_driver, mysql_driver, oracle_driver, pg_driver,
    redis_driver, snowflake_driver, sqlite_driver, sqlserver_driver,
};

/// 是否已有真驱动（决定树上要不要建连、页签要不要真取数）。
pub fn is_real(kind: DbKind) -> bool {
    matches!(
        kind,
        DbKind::SQLite
            | DbKind::Access
            | DbKind::PostgreSql
            | DbKind::MySql
            | DbKind::MariaDb
            | DbKind::SqlServer
            | DbKind::MongoDb
            | DbKind::Redis
            | DbKind::ClickHouse
            | DbKind::Snowflake
            | DbKind::Oracle
    )
}

/// 引擎层是否只读（MongoDB 走游标写回，Access 是纯 Rust 解析文件页）。
/// 网格编辑、建表 / 改表、导入、复制粘贴全部按这道门收放。
///
/// ClickHouse 也走这道门：它没有事务，`GridChanges` 「一次写回包在一个事务里、
/// 任何一条失败整体回滚」的契约在这里做不到——半截成功的写回比不让写危险得多。
/// 另外 UPDATE / DELETE 只对 MergeTree 系成立且是异步 mutation，语义与网格的
/// 「改一格就生效」对不上。
///
/// Snowflake 同样先按只读交付：SQL API 本身能写，但没有连真机回归就把写口开着，
/// 风险落在用户数据那边；取数 / 目录 / 查询页是真实链路，写语句在客户端就拒。
pub fn is_read_only(kind: DbKind) -> bool {
    matches!(
        kind,
        DbKind::MongoDb | DbKind::Access | DbKind::ClickHouse | DbKind::Snowflake
    )
}

/// 引擎层是否连 DDL 都下不了。与 [`is_read_only`]（**数据写回**只读）正交：
/// 后者管网格 INSERT/UPDATE/DELETE、导入、复制粘贴这类会动用户数据的路径；
/// 这里只管建表 / 改表 / 删表这类结构变更。
///
/// - MongoDB：没有 SQL 层，DDL 无从下发。
/// - Access：纯 Rust 只读解析库文件，不开写。
/// - Snowflake：SQL API 能 DDL，但未连真机回归就不开写口（同 [`is_read_only`] 的保守取向）。
/// - ClickHouse：**不在这里**——它的 CREATE / DROP 是同步可下发的，只是网格数据写回
///   受限（见 [`is_read_only`]）。所以 ClickHouse 可以打开「新建表」设计器、走 DDL 通路。
pub fn ddl_read_only(kind: DbKind) -> bool {
    matches!(kind, DbKind::MongoDb | DbKind::Access | DbKind::Snowflake)
}

/// 这条连接走不走真库。
///
/// 引擎有真驱动 ≠ 这条连接连真库：标了 `demo` 的演示条目只提供假数据，
/// 树照样能展开看结构，但不会去连那台演示主机。
pub fn is_real_conn(conn: &Connection) -> bool {
    is_real(conn.kind) && !conn.demo
}

/// 连接表单里的密码（空串即无密码）。Access 的加密库走这个字段。
pub fn conn_password(conn: &Connection) -> Option<String> {
    (!conn.password.is_empty()).then(|| conn.password.clone())
}

/// 连接表单 → PG 档位。`db` 为空时兜到维护库 `postgres`（列库清单用的就是它）。
pub fn pg_params(conn: &Connection, db: &str) -> pg_driver::Params {
    let dbname = db.trim();
    pg_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 5432 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
        dbname: if dbname.is_empty() {
            "postgres".to_string()
        } else {
            dbname.to_string()
        },
    }
}

/// 连接表单 → MySQL 档位。MySQL 一条连接能看全部库，`dbname` 只是登录时
/// 落在哪个库，取数一律走 `库.表` 全限定。MariaDB 走同一份参数（同一套客户端
/// 协议），只在 `mariadb` 上留个记号给方言分叉用。
pub fn mysql_params(conn: &Connection) -> mysql_driver::Params {
    mysql_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 3306 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
        dbname: conn.database.trim().to_string(),
        mariadb: conn.kind == DbKind::MariaDb,
    }
}

/// 连接表单 → SQL Server 档位。登录库留空由驱动兜到 `master`。
pub fn sqlserver_params(conn: &Connection, db: &str) -> sqlserver_driver::Params {
    let dbname = if db.trim().is_empty() {
        conn.database.trim().to_string()
    } else {
        db.trim().to_string()
    };
    sqlserver_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 1433 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
        dbname,
    }
}

/// 连接表单 → ClickHouse 档位。一条连接看全部库，取数走 `` `库`.`表` `` 全限定，
/// 所以 `dbname` 只是查询页里不带库名的表名落在哪。
pub fn clickhouse_params(conn: &Connection, db: &str) -> clickhouse_driver::Params {
    let dbname = if db.trim().is_empty() {
        conn.database.trim().to_string()
    } else {
        db.trim().to_string()
    };
    clickhouse_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 8123 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
        dbname,
    }
}

/// 连接表单 → Snowflake 档位。账号写「服务器」里，认证看连接自带的
/// `snowflake` 小节：密钥对模式走私钥文件现签 JWT，令牌模式直接把口令当 Bearer；
/// 两种都没有就不填（驱动侧报「需要私钥文件或访问令牌」）。
pub fn snowflake_params(conn: &Connection, db: &str) -> snowflake_driver::Params {
    let opts = conn.snowflake.clone().unwrap_or_default();
    let token = if opts.auth == crate::mock::SfAuth::Token {
        conn.password.trim().to_string()
    } else {
        String::new()
    };
    snowflake_driver::Params {
        account: conn.host.trim().to_string(),
        port: if conn.port == 0 { 443 } else { conn.port },
        user: conn.user.trim().to_string(),
        token,
        key_path: opts.key_path.trim().to_string(),
        warehouse: opts.warehouse.trim().to_string(),
        role: opts.role.trim().to_string(),
        database: if db.trim().is_empty() {
            conn.database.trim().to_string()
        } else {
            db.trim().to_string()
        },
    }
}

/// 连接表单 → Oracle 档位。Oracle 没有「库 → 模式 → 表」三层：模式就是用户，
/// 表名两段 `模式.表`；「初始数据库」栏存的是服务名（或 SID），只参与登录，
/// 不进表名。
///
/// 参数里没有 `db`：一条 TNS 会话只能落在登录时选的那个容器里，切换树中的库
/// 节点不会换服务（`SYS_CONTEXT` 报的库名也可能与服务名不同名，拿它当登录串
/// 会连不上），所以服务名恒取连接表单。
pub fn oracle_params(conn: &Connection) -> oracle_driver::Params {
    let opts = conn.oracle.clone().unwrap_or_default();
    oracle_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 1521 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
        service: conn.database.trim().to_string(),
        sid: opts.sid,
    }
}

/// 连接表单 → MongoDB 档位。URI 的认证库固定 `admin`（与 Flutter 版一致）。
pub fn mongo_params(conn: &Connection) -> mongo_driver::Params {
    mongo_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 27017 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
    }
}

/// 连接表单 → Redis 档位（库序号由 KV 页签自己选）。
pub fn redis_params(conn: &Connection) -> redis_driver::Params {
    redis_driver::Params {
        host: conn.host.trim().to_string(),
        port: if conn.port == 0 { 6379 } else { conn.port },
        user: conn.user.clone(),
        password: conn.password.clone(),
    }
}

/// 一个可寻址的真库落点。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Sqlite {
        conn: String,
        db: String,
        path: String,
    },
    /// Access 档只有一个库文件：`db` 坐标（文件名的库节点）不参与寻址，
    /// 取数直接按连接锁住的 `PageReader` 走。
    Access {
        conn: String,
        path: String,
        password: Option<String>,
    },
    Pg {
        conn: String,
        db: String,
        schema: String,
        params: pg_driver::Params,
    },
    /// MariaDB 复用这一档（同一套客户端协议），方言看 `params.mariadb`。
    MySql {
        conn: String,
        db: String,
        params: mysql_driver::Params,
    },
    SqlServer {
        conn: String,
        db: String,
        schema: String,
        params: sqlserver_driver::Params,
    },
    Mongo {
        conn: String,
        db: String,
        params: mongo_driver::Params,
    },
    /// ClickHouse 与 MySQL 同构：一条连接看全部库，没有模式层。
    ClickHouse {
        conn: String,
        db: String,
        params: clickhouse_driver::Params,
    },
    /// Snowflake 取数必须给三段名，所以 `schema` 随档位一起带下去，
    /// 树里没给模式时兜默认 `PUBLIC`。
    Snowflake {
        conn: String,
        db: String,
        schema: String,
        params: snowflake_driver::Params,
    },
    /// Oracle 的「库」就是登录的那个服务，模式 = 用户；表名两段，
    /// `db` 只用于把树节点与页签坐标对上，不进限定名。
    Oracle {
        conn: String,
        db: String,
        schema: String,
        params: oracle_driver::Params,
    },
}

/// 用户常驻事务句柄。持有与读缓存隔离的独立物理连接；
/// 未显式提交 / 回滚就被丢弃时，`Drop` 自动回滚（避免悬挂事务）。
pub struct TxHandle {
    inner: Box<dyn TxBackend>,
    done: bool,
}

/// 事务后端统一接口：每个驱动实现一个持有独立连接的类型，
/// `execute` 复用该驱动既有的 `execute_on`。
pub trait TxBackend: Send {
    fn execute(&mut self, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String>;
    fn commit(&mut self) -> Result<(), String>;
    fn rollback(&mut self) -> Result<(), String>;
    /// 事务连接是否还能用。默认所有驱动都活着；只有「语句失败会把会话整个打断」
    /// 的驱动（Oracle）需要覆盖，脚本据此停下并标出这批已随会话回滚。
    fn is_alive(&self) -> bool {
        true
    }
}

impl TxHandle {
    pub(crate) fn new(inner: Box<dyn TxBackend>) -> Self {
        TxHandle { inner, done: false }
    }
    /// 在事务内执行一条语句（复用各驱动既有的 `execute_on`）。
    pub fn execute(&mut self, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String> {
        self.inner.execute(stmt, max_rows)
    }
    /// 提交并消费句柄（drop 不再回滚）。
    pub fn commit(mut self) -> Result<(), String> {
        self.done = true;
        self.inner.commit()
    }
    /// 回滚并消费句柄。
    pub fn rollback(mut self) -> Result<(), String> {
        self.done = true;
        self.inner.rollback()
    }
    /// 是否仍在事务中（未被提交 / 回滚过）。
    pub fn active(&self) -> bool {
        !self.done
    }
    /// 事务还能不能继续跑语句：已提交 / 已回滚，或连接被服务端打断，都不行。
    pub fn alive(&self) -> bool {
        self.active() && self.inner.is_alive()
    }
}

impl Drop for TxHandle {
    fn drop(&mut self) {
        if !self.done {
            // 页签关闭 / 连接断开等异常路径：尽力回滚，失败忽略。
            let _ = self.inner.rollback();
        }
    }
}

/// 数据库扩展清单（仅 PostgreSQL 有意义）。
pub struct ExtensionLists {
    /// 已安装：(extname, extversion)，按名字升序。
    pub installed: Vec<(String, String)>,
    /// 可安装：(name, default_version)，已刨掉已装的，按名字升序。
    pub available: Vec<(String, String)>,
}

impl Target {
    /// 由连接 + 页签的库 / 模式坐标得到；还没有真驱动的引擎返回 None。
    /// `schema` 传空时 PG 兜到 `public`。
    pub fn of(conn: &Connection, db: &str, schema: &str) -> Option<Target> {
        // 演示条目只给假数据，不落真库
        if conn.demo {
            return None;
        }
        match conn.kind {
            DbKind::SQLite => Some(Target::Sqlite {
                conn: conn.name.clone(),
                db: db.to_string(),
                path: catalog::sqlite_path(conn),
            }),
            DbKind::Access => Some(Target::Access {
                conn: conn.name.clone(),
                path: catalog::access_path(conn),
                password: conn_password(conn),
            }),
            DbKind::PostgreSql => {
                let schema = schema.trim();
                Some(Target::Pg {
                    conn: conn.name.clone(),
                    db: db.to_string(),
                    schema: if schema.is_empty() {
                        "public".to_string()
                    } else {
                        schema.to_string()
                    },
                    params: pg_params(conn, db),
                })
            }
            // MySQL / MariaDB 没有模式层：库下面直接是表 / 视图
            DbKind::MySql | DbKind::MariaDb => {
                let db = db.trim();
                let mut params = mysql_params(conn);
                // 查询页的库下拉优先于连接表单里的默认库：后台脚本另开连接跑，
                // 不带库名的表名要靠登录默认库才能解析。
                if !db.is_empty() {
                    params.dbname = db.to_string();
                }
                Some(Target::MySql {
                    conn: conn.name.clone(),
                    db: db.to_string(),
                    params,
                })
            }
            DbKind::SqlServer => Some(Target::SqlServer {
                conn: conn.name.clone(),
                db: db.to_string(),
                schema: if schema.trim().is_empty() {
                    "dbo".to_string()
                } else {
                    schema.trim().to_string()
                },
                params: sqlserver_params(conn, db),
            }),
            DbKind::MongoDb => Some(Target::Mongo {
                conn: conn.name.clone(),
                db: db.to_string(),
                params: mongo_params(conn),
            }),
            // ClickHouse 没有模式层：库下面直接是表 / 视图 / 物化视图
            DbKind::ClickHouse => Some(Target::ClickHouse {
                conn: conn.name.clone(),
                db: db.to_string(),
                params: clickhouse_params(conn, db),
            }),
            // Snowflake 三段名：库 + 模式都从树里取，没有模式上下文时补默认 PUBLIC
            DbKind::Snowflake => Some(Target::Snowflake {
                conn: conn.name.clone(),
                db: db.to_string(),
                schema: if schema.trim().is_empty() {
                    snowflake_driver::DEFAULT_SCHEMA.to_string()
                } else {
                    schema.trim().to_string()
                },
                params: snowflake_params(conn, db),
            }),
            // Oracle 的树没有真正的库层：库节点就是登录的服务，模式 = 用户。
            // 页签没带模式坐标时兜到登录用户（未加引号建的用户在服务端已折叠
            // 成大写，与 ALL_USERS 里显示的名字一致），SQL 一律带限定名
            DbKind::Oracle => Some(Target::Oracle {
                conn: conn.name.clone(),
                db: db.to_string(),
                schema: if schema.trim().is_empty() {
                    conn.user.trim().to_ascii_uppercase()
                } else {
                    schema.trim().to_string()
                },
                params: oracle_params(conn),
            }),
            // Redis 没有表 / SQL：键浏览走自己的页签
            _ => None,
        }
    }

    pub fn kind(&self) -> DbKind {
        match self {
            Target::Sqlite { .. } => DbKind::SQLite,
            Target::Access { .. } => DbKind::Access,
            Target::Pg { .. } => DbKind::PostgreSql,
            // MariaDB 与 MySQL 共用 MySQL 驱动落点，靠参数里的记号分辨方言
            Target::MySql { params, .. } => {
                if params.mariadb {
                    DbKind::MariaDb
                } else {
                    DbKind::MySql
                }
            }
            Target::SqlServer { .. } => DbKind::SqlServer,
            Target::Mongo { .. } => DbKind::MongoDb,
            Target::ClickHouse { .. } => DbKind::ClickHouse,
            // Snowflake 也是「一条连接看全部库」：账号即 endpoint，库切换走 USE
            Target::Snowflake { .. } => DbKind::Snowflake,
            Target::Oracle { .. } => DbKind::Oracle,
        }
    }

    /// 驱动注册表的键（PG 每个库一条连接，键里必须带库名；
    /// MySQL 一条连接看全部库，键就是连接名）。
    fn keyed(&self) -> String {
        match self {
            Target::Sqlite { conn, .. } | Target::Access { conn, .. } => conn.clone(),
            Target::Pg { conn, db, .. } => pg_driver::key(conn, db),
            Target::MySql { conn, .. }
            | Target::SqlServer { conn, .. }
            | Target::Mongo { conn, .. }
            | Target::ClickHouse { conn, .. }
            | Target::Snowflake { conn, .. }
            // Oracle 一条会话就是一个服务，键不带库名
            | Target::Oracle { conn, .. } => conn.clone(),
        }
    }

    /// 驱动拼 SQL 用的限定名：SQLite 是库（ATTACH）名，PG 是模式名，
    /// MySQL 是库名，SQL Server 是模式名，MongoDB 是库名，ClickHouse 是库名，
    /// Snowflake 是模式名（库另走三段名拼装）。
    /// Oracle 是模式名（= 登录用户）。
    pub(crate) fn space(&self) -> &str {
        match self {
            Target::Sqlite { db, .. } => db,
            // Access 没有库 / 模式限定：表名就是表名
            Target::Access { .. } => "",
            Target::Pg { schema, .. } => schema,
            Target::MySql { db, .. } => db,
            Target::SqlServer { schema, .. } => schema,
            Target::Mongo { db, .. } => db,
            Target::ClickHouse { db, .. } => db,
            Target::Snowflake { schema, .. } => schema,
            Target::Oracle { schema, .. } => schema,
        }
    }

    /// 该方言的标识符引用形式（MySQL / ClickHouse 反引号，SQL Server 方括号，
    /// 其余双引号，内部同名符双写）。
    pub fn quote(&self, ident: &str) -> String {
        match self {
            Target::MySql { .. } | Target::ClickHouse { .. } => {
                format!("`{}`", ident.replace('`', "``"))
            }
            Target::SqlServer { .. } => sqlserver_driver::quote_ident(ident),
            // Access 的标识符用方括号，内部 `]` 双写；只用于状态栏展示的 SQL
            Target::Access { .. } => format!("[{}]", ident.replace(']', "]]")),
            _ => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// 限定名的前缀部分（含末尾的点）；没有前缀时是空串。
    pub fn qualified_prefix(&self) -> String {
        let space = self.space();
        if space.is_empty() {
            String::new()
        } else {
            format!("{}.", self.quote(space))
        }
    }

    /// DDL 用的表限定名（`库.表` / `模式.表` / SQL Server 与 Snowflake 三段），
    /// 与取数侧同一套方言口径。
    pub fn qualified_table(&self, table: &str) -> String {
        match self {
            Target::SqlServer { db, schema, .. } => sqlserver_driver::qualify(db, schema, table),
            Target::Snowflake { db, schema, .. } => snowflake_driver::qualify(db, schema, table),
            // Oracle 两段名 `模式.表`：服务名不参与限定
            Target::Oracle { db, schema, .. } => oracle_driver::qualify(db, schema, table),
            _ => format!("{}{}", self.qualified_prefix(), self.quote(table)),
        }
    }

    /// 每个真库操作前先走这一步：SQLite 确保文件句柄在，PG 按库惰性建连，
    /// MySQL / SQL Server / MongoDB 按连接惰性建连。
    fn ensure(&self) -> Result<(), String> {
        match self {
            Target::Sqlite { conn, path, .. } => sqlite_driver::ensure(conn, path),
            Target::Access {
                conn, path, password, ..
            } => access_driver::ensure(conn, path, password.as_deref()),
            Target::Pg { params, .. } => pg_driver::ensure(&self.keyed(), params),
            Target::MySql { params, .. } => mysql_driver::ensure(&self.keyed(), params),
            Target::SqlServer { params, .. } => sqlserver_driver::ensure(&self.keyed(), params),
            Target::Mongo { params, .. } => mongo_driver::ensure(&self.keyed(), params),
            Target::ClickHouse { params, .. } => clickhouse_driver::ensure(&self.keyed(), params),
            Target::Snowflake { params, .. } => snowflake_driver::ensure(&self.keyed(), params),
            Target::Oracle { params, .. } => {
                oracle_driver::ensure(&self.keyed(), params).map_err(|e| oracle_driver::explain(&e.msg))
            }
        }
    }

    /// 驱动此刻还留着这条连接吗。服务端判死一条连接时，驱动是在失败那一步
    /// 才把句柄摘掉的（空闲期没人去探测），所以这里读的是「摘完之后的状态」：
    /// 没了＝上一条是因为连接断了才失败，值得当场上重连再试一次。
    fn is_live(&self) -> bool {
        match self {
            Target::Sqlite { conn, .. } => sqlite_driver::is_open(conn),
            Target::Access { conn, .. } => access_driver::is_open(conn),
            Target::Pg { .. } => pg_driver::is_open(&self.keyed()),
            Target::MySql { .. } => mysql_driver::is_open(&self.keyed()),
            Target::SqlServer { .. } => sqlserver_driver::is_open(&self.keyed()),
            Target::Mongo { .. } => mongo_driver::is_open(&self.keyed()),
            Target::ClickHouse { .. } => clickhouse_driver::is_open(&self.keyed()),
            Target::Snowflake { .. } => snowflake_driver::is_open(&self.keyed()),
            Target::Oracle { .. } => oracle_driver::is_open(&self.keyed()),
        }
    }

    /// 只读操作跑这一层：失败且句柄已被驱动摘掉（说明是连接断了，不是这条 SQL
    /// 或数据本身的问题），就当场上重连再跑一次，用户点一下刷新即恢复，不用
    /// 先失败一次再刷第二遍。重连也失败就把连接错误报出去。
    /// 写回不走这里——重放一条可能已经到达服务端的写，风险比多取一次数大得多。
    fn read_retry<T>(&self, f: impl Fn() -> Result<T, String>) -> Result<T, String> {
        match f() {
            Err(_) if !self.is_live() => match self.ensure() {
                Ok(()) => f(),
                Err(reconnect) => Err(reconnect),
            },
            r => r,
        }
    }

    /// 一次取回的最大行数（各驱动里定，这里只转发）。
    pub fn row_limit(&self) -> usize {
        match self {
            Target::Sqlite { .. } => sqlite_driver::QUERY_ROW_LIMIT,
            Target::Access { .. } => access_driver::QUERY_ROW_LIMIT,
            Target::Pg { .. } => pg_driver::QUERY_ROW_LIMIT,
            Target::MySql { .. } => mysql_driver::QUERY_ROW_LIMIT,
            Target::SqlServer { .. } => sqlserver_driver::QUERY_ROW_LIMIT,
            Target::Mongo { .. } => mongo_driver::QUERY_ROW_LIMIT,
            Target::ClickHouse { .. } => clickhouse_driver::QUERY_ROW_LIMIT,
            Target::Snowflake { .. } => snowflake_driver::QUERY_ROW_LIMIT,
            Target::Oracle { .. } => oracle_driver::QUERY_ROW_LIMIT,
        }
    }

    /// 表页取数（WHERE / ORDER BY / LIMIT / OFFSET 全部下推）。
    pub fn select_table(
        &self,
        table: &str,
        where_sql: Option<&str>,
        orders: &[(String, bool)],
        offset: usize,
        limit: usize,
    ) -> Result<SelectPage, String> {
        self.read_retry(|| self.select_page_run(table, where_sql, orders, offset, limit))
    }

    fn select_page_run(
        &self,
        table: &str,
        where_sql: Option<&str>,
        orders: &[(String, bool)],
        offset: usize,
        limit: usize,
    ) -> Result<SelectPage, String> {
        self.ensure()?;
        match self {
            Target::Sqlite { conn, .. } => sqlite_driver::select_table(
                conn,
                self.space(),
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::Pg { .. } => pg_driver::select_table(
                &self.keyed(),
                self.space(),
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::MySql { params, .. } => mysql_driver::select_table(
                &self.keyed(),
                params,
                self.space(),
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::ClickHouse { params, .. } => clickhouse_driver::select_table(
                &self.keyed(),
                params,
                self.space(),
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::Snowflake {
                db, schema, params, ..
            } => snowflake_driver::select_table(
                &self.keyed(),
                params,
                db,
                schema,
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::Oracle { db, schema, params, .. } => oracle_driver::select_table(
                &self.keyed(),
                params,
                db,
                schema,
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::SqlServer {
                db, schema, params, ..
            } => sqlserver_driver::select_table(
                &self.keyed(),
                params,
                db,
                schema,
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            Target::Mongo { db, params, .. } => mongo_driver::select_docs(
                &self.keyed(),
                params,
                db,
                table,
                where_sql,
                orders,
                offset,
                limit,
            ),
            // Access 没有可下推的 WHERE / ORDER BY：页签走整表物化 + 本地筛选
            // 排序（见界面 `load_table_page`），这里只按偏移交付数据。
            Target::Access { conn, .. } => access_driver::select_page(conn, table, offset, limit),
        }
    }

    /// 当前筛选条件下的总行数。
    pub fn count_table(&self, table: &str, where_sql: Option<&str>) -> Result<usize, String> {
        self.read_retry(|| self.count_run(table, where_sql))
    }

    fn count_run(&self, table: &str, where_sql: Option<&str>) -> Result<usize, String> {
        self.ensure()?;
        match self {
            Target::Sqlite { conn, .. } => {
                sqlite_driver::count_table(conn, self.space(), table, where_sql)
            }
            Target::Pg { .. } => pg_driver::count_table(&self.keyed(), self.space(), table, where_sql),
            Target::MySql { .. } => {
                mysql_driver::count_table(&self.keyed(), self.space(), table, where_sql)
            }
            Target::ClickHouse { db, params, .. } => {
                clickhouse_driver::count_table(&self.keyed(), params, db, table, where_sql)
            }
            Target::Snowflake { db, schema, params, .. } => {
                snowflake_driver::count_table(&self.keyed(), params, db, schema, table, where_sql)
            }
            Target::Oracle { db, schema, params, .. } => {
                oracle_driver::count_table(&self.keyed(), params, db, schema, table, where_sql)
            }
            Target::SqlServer {
                db, schema, params, ..
            } => sqlserver_driver::count_table(
                &self.keyed(),
                params,
                db,
                schema,
                table,
                where_sql,
            ),
            Target::Mongo { db, params, .. } => {
                mongo_driver::count_docs(&self.keyed(), params, db, table)
            }
            // 行数取表头缓存；本地筛选下的计数由界面按物化行算
            Target::Access { conn, .. } => access_driver::count_rows(conn, table),
        }
    }

    /// 表页实际执行的 SQL（状态栏展示用）。SQLite 用 `SELECT *`，列清单不入库。
    pub fn page_sql(
        &self,
        cols: &[ColMeta],
        table: &str,
        where_sql: Option<&str>,
        orders: &[(String, bool)],
        limit: usize,
        offset: usize,
    ) -> String {
        match self {
            Target::Sqlite { db, .. } => {
                sqlite_driver::select_table_sql(db, table, where_sql, orders, limit, offset)
            }
            Target::Pg { .. } => pg_driver::select_table_sql(
                cols,
                self.space(),
                table,
                where_sql,
                orders,
                limit,
                offset,
            ),
            Target::MySql { .. } => mysql_driver::select_table_sql(
                cols,
                self.space(),
                table,
                where_sql,
                orders,
                limit,
                offset,
            ),
            Target::ClickHouse { .. } => clickhouse_driver::select_table_sql(
                cols,
                self.space(),
                table,
                where_sql,
                orders,
                limit,
                offset,
            ),
            Target::Snowflake { db, schema, .. } => snowflake_driver::select_table_sql(
                cols, db, schema, table, where_sql, orders, limit, offset,
            ),
            Target::Oracle { db, schema, .. } => oracle_driver::select_table_sql(
                cols, db, schema, table, where_sql, orders, limit, offset,
            ),
            Target::SqlServer {
                db, schema, ..
            } => sqlserver_driver::select_table_sql(
                cols, db, schema, table, where_sql, orders, limit, offset,
            ),
            Target::Mongo { db, .. } => {
                mongo_driver::page_sql(db, table, orders, limit, offset)
            }
            // Access 不跑 SQL：状态栏只展示等价的「整表读取」
            Target::Access { .. } => format!("SELECT * FROM {}", self.qualified_table(table)),
        }
    }

    /// 该库（该模式）下「表 → 列」，SQL 编辑器补全用。一次目录查询取回，
    /// 替代旧版「全库扁名列名」——那样没法做别名 / 限定名补全。
    pub fn columns_by_table(&self) -> Vec<(String, Vec<String>)> {
        if self.ensure().is_err() {
            return Vec::new();
        }
        match self {
            Target::Sqlite { conn, .. } => {
                sqlite_driver::all_columns_by_table(conn, self.space())
            }
            Target::Pg { .. } => pg_driver::all_columns_by_table(&self.keyed(), self.space()),
            Target::MySql { params, .. } => {
                mysql_driver::all_columns_by_table(params, self.space())
            }
            Target::ClickHouse { db, params, .. } => {
                clickhouse_driver::all_columns_by_table(params, db)
            }
            Target::Snowflake { db, params, .. } => snowflake_driver::all_columns_by_table(params, db),
            // 补全按当前模式（= 用户）收口，与其它方言的「本库表 → 列」同构
            Target::Oracle { schema, params, .. } => oracle_driver::dict(
                &self.keyed(),
                params,
                |c| Ok(oracle_driver::all_columns_by_table(c, schema)),
            )
            .unwrap_or_default(),
            Target::SqlServer {
                schema, params, ..
            } => sqlserver_driver::all_columns_by_table(&self.keyed(), params, schema),
            Target::Access { conn, .. } => access_driver::all_columns_by_table(conn),
            // MongoDB 没有固定列：补全只能按集合名做，列名留给网格按文档现算
            Target::Mongo { .. } => Vec::new(),
        }
    }

    /// 「解释」实际下发的语句。SQLite 的 `EXPLAIN` 出的是字节码，可读计划
    /// 要 `EXPLAIN QUERY PLAN`；MySQL / PG 直接用 `EXPLAIN`。用户已经自己写了
    /// EXPLAIN 就原样执行，不叠第二层。
    pub fn explain_sql(&self, stmt: &str) -> String {
        let stmt = stmt.trim();
        let already = stmt
            .get(..7)
            .is_some_and(|head| head.eq_ignore_ascii_case("explain"));
        if already {
            return stmt.to_string();
        }
        match self {
            Target::Sqlite { .. } => format!("EXPLAIN QUERY PLAN {stmt}"),
            Target::SqlServer { .. } => format!("SET SHOWPLAN_ALL ON; {stmt}"),
            // Access 不执行 SQL，没有可解释的执行计划
            Target::Access { .. } | Target::Mongo { .. } => stmt.to_string(),
            Target::Pg { .. }
            | Target::MySql { .. }
            | Target::ClickHouse { .. }
            | Target::Snowflake { .. } => format!("EXPLAIN {stmt}"),
            // Oracle 的可读计划要两趟（EXPLAIN PLAN FOR 写 PLAN_TABLE，再由
            // DBMS_XPLAN.DISPLAY 取回），单语句接口给不出结果集；菜单层挡掉入口
            Target::Oracle { .. } => format!("EXPLAIN PLAN FOR {stmt}"),
        }
    }

    /// 执行一条语句（查询页 / 建表等）。MongoDB 没有 SQL 语句这一层。
    pub fn execute(&self, stmt: &str, max_rows: usize) -> Result<ExecOutcome, String> {
        self.ensure()?;
        match self {
            Target::Sqlite { conn, .. } => sqlite_driver::execute_stmt(conn, stmt, max_rows),
            Target::Pg { .. } => pg_driver::execute_stmt(&self.keyed(), stmt, max_rows),
            Target::MySql { .. } => {
                mysql_driver::execute_stmt(&self.keyed(), self.space(), stmt, max_rows)
            }
            Target::ClickHouse { db, params, .. } => {
                clickhouse_driver::execute_stmt(&self.keyed(), params, db, stmt, max_rows)
            }
            Target::Snowflake { db, params, .. } => {
                snowflake_driver::execute_stmt(&self.keyed(), params, db, stmt, max_rows)
            }
            Target::SqlServer { .. } => sqlserver_driver::execute_stmt(&self.keyed(), stmt, max_rows),
            Target::Oracle { .. } => oracle_driver::execute_stmt(&self.keyed(), stmt, max_rows),
            Target::Mongo { .. } => Err("MongoDB 不支持 SQL 语句执行，请使用集合浏览".to_string()),
            Target::Access { .. } => {
                Err("Access 连接为只读，不支持执行 SQL 语句".to_string())
            }
        }
    }

    /// 该目标是否支持用户事务（SQLite / PG / MySQL / SQLServer 支持；
    /// Access 只读、Mongo 无 SQL、ClickHouse 没有事务、Snowflake 走 SQL API
    /// 每请求一条语句且没有会话级事务句柄，故不支持）。
    pub fn supports_tx(&self) -> bool {
        !matches!(
            self,
            Target::Access { .. }
                | Target::Mongo { .. }
                | Target::ClickHouse { .. }
                | Target::Snowflake { .. }
        )
    }

    /// 开一条与读缓存隔离的独立连接并 `BEGIN`。返回的句柄走 `TxHandle`
    /// （`Drop` 未提交自动回滚），调用方负责把它挂到对应的页签上。
    pub fn begin_tx(&self) -> Result<TxHandle, String> {
        match self {
            Target::Sqlite { path, .. } => {
                sqlite_driver::begin_tx(path).map(|t| TxHandle::new(Box::new(t)))
            }
            Target::Pg { params, .. } => {
                pg_driver::begin_tx(params).map(|t| TxHandle::new(Box::new(t)))
            }
            Target::MySql { params, .. } => {
                mysql_driver::begin_tx(params).map(|t| TxHandle::new(Box::new(t)))
            }
            Target::SqlServer { params, .. } => {
                sqlserver_driver::begin_tx(params).map(|t| TxHandle::new(Box::new(t)))
            }
            Target::Access { .. } | Target::Mongo { .. } | Target::ClickHouse { .. } => {
                Err("该连接类型不支持用户事务".to_string())
            }
            Target::Snowflake { .. } => Err(
                "Snowflake 档当前只读，SQL API 也没有跨请求的事务句柄，不支持用户事务".to_string(),
            ),
            Target::Oracle { params, .. } => oracle_driver::OracleTx::begin(params, &self.keyed())
                .map(|t| TxHandle::new(Box::new(t)))
                .map_err(|e| oracle_driver::explain(&e.msg)),
        }
    }

    /// MCP / 单语句后台执行：每次自开一条连接并挂上取消通道，超时可真正掐断
    /// 语句，慢查询也不会堵住共享连接上的取数 / 目录调用；连接用完即弃，
    /// 顺带把多语句脚本留下的事务一并丢掉。
    #[allow(dead_code)] // 只有 MCP 后台（lib）调用，UI 那份拷贝用不到
    pub fn run_statement(
        &self,
        job: &Job,
        stmt: &str,
        max_rows: usize,
    ) -> Result<ExecOutcome, String> {
        match (self, job) {
            (Target::Sqlite { conn, path, .. }, Job::Sqlite(j)) => {
                sqlite_driver::execute_job(conn, path, j, stmt, max_rows)
            }
            (Target::Pg { params, .. }, Job::Pg(j)) => {
                pg_driver::execute_job(j, params, stmt, max_rows)
            }
            (Target::MySql { db, params, .. }, Job::MySql(j)) => {
                mysql_driver::execute_job(j, params, db, stmt, max_rows)
            }
            (Target::ClickHouse { db, params, .. }, Job::ClickHouse(j)) => {
                clickhouse_driver::execute_job(j, params, db, stmt, max_rows)
            }
            (Target::Snowflake { db, params, .. }, Job::Snowflake(j)) => {
                snowflake_driver::execute_job(j, params, db, stmt, max_rows)
            }
            (Target::SqlServer { .. }, Job::SqlServer(j)) => {
                sqlserver_driver::execute_job(j, stmt, max_rows)
            }
            (Target::Oracle { params, .. }, Job::Oracle(j)) => {
                oracle_driver::execute_job(j, params, stmt, max_rows)
            }
            (Target::Access { .. } | Target::Mongo { .. }, _) => {
                Err("该连接不支持执行 SQL 语句".to_string())
            }
            _ => Err("连接类型已变更，请重新执行".to_string()),
        }
    }

    /// 网格工作集写回。MongoDB / Access 只读。
    pub fn apply(&self, ch: &GridChanges<'_>) -> Result<String, String> {
        self.ensure()?;
        match self {
            Target::Sqlite { conn, .. } => sqlite_driver::apply_changes(conn, self.space(), ch),
            Target::Pg { .. } => pg_driver::apply_changes(&self.keyed(), self.space(), ch),
            Target::MySql { .. } => mysql_driver::apply_changes(&self.keyed(), self.space(), ch),
            Target::SqlServer {
                db, schema, params, ..
            } => sqlserver_driver::apply_changes(&self.keyed(), params, db, schema, ch),
            Target::Mongo { .. } => Err("MongoDB 连接为只读，暂不支持写回".to_string()),
            Target::Access { .. } => Err("Access 连接为只读，暂不支持写回".to_string()),
            // ClickHouse 的 UPDATE / DELETE 是异步 mutation，且没有事务可以兜住
            // 半截失败的写回，写回入口在这道门就收住（见 is_read_only）
            Target::ClickHouse { .. } => {
                Err("ClickHouse 连接为只读：该引擎没有事务，不支持网格写回".to_string())
            }
            Target::Snowflake { .. } => {
                Err(snowflake_driver::WRITE_DENIED.to_string())
            }
            Target::Oracle { db, schema, params, .. } => {
                oracle_driver::apply_changes(&self.keyed(), params, db, schema, ch)
            }
        }
    }

    /// 在目标服务器上新建一个库（DDL：`CREATE DATABASE`）。
    ///
    /// 走法：
    /// - PostgreSQL：`CREATE DATABASE` 不能进事务块，用维护库（db 兜到
    ///   `postgres`）的独立 autocommit 连接跑；
    /// - MySQL：当前连接一条看全部库，空 db 即不切库，直接 `CREATE DATABASE`；
    /// - SQL Server：本地 `master` 默认落点不影响跨库建库，直接 `CREATE DATABASE`；
    /// - SQLite / Access / Mongo：无服务器级建库 DDL（SQLite 建库 = 新建文件，
    ///   Access 只读），直接报错，由菜单层转去「新建连接」。
    pub fn create_database(&self, name: &str) -> Result<(), String> {
        let q = self.quote(name);
        match self {
            Target::Pg { conn, params, .. } => {
                // CREATE DATABASE 不能进事务块：单开一条连到维护库 postgres
                // 的 autocommit 连接，绕开当前库那条可能处于事务态的连接。
                let maint = params.for_db("postgres");
                let maint_key = pg_driver::key(conn, "postgres");
                pg_driver::ensure(&maint_key, &maint)?;
                pg_driver::execute_stmt(&maint_key, &format!("CREATE DATABASE {q}"), 0)
                    .map(|_| ())
            }
            Target::MySql { conn, .. } => {
                mysql_driver::execute_stmt(conn, "", &format!("CREATE DATABASE {q}"), 0)
                    .map(|_| ())
            }
            Target::SqlServer { conn, .. } => {
                sqlserver_driver::execute_stmt(conn, &format!("CREATE DATABASE {q}"), 0)
                    .map(|_| ())
            }
            Target::ClickHouse { conn, params, .. } => {
                clickhouse_driver::execute_stmt(conn, params, "", &format!("CREATE DATABASE {q}"), 0)
                    .map(|_| ())
            }
            Target::Access { .. } | Target::Sqlite { .. } | Target::Mongo { .. } => Err(
                "该连接类型不支持通过 DDL 新建库（SQLite 请使用「新建连接」新建库文件，Access 为只读）"
                    .to_string(),
            ),
            Target::Snowflake { .. } => Err(snowflake_driver::WRITE_DENIED.to_string()),
            // Oracle 的「库」是实例里的服务：可插拔库要 DBA 权限，不在客户端提供
            Target::Oracle { .. } => Err(
                "Oracle 一个连接就是一个服务，建库要 DBA 的 CREATE PLUGGABLE DATABASE 权限"
                    .to_string(),
            ),
        }
    }

    /// 删除服务器上的一个库（DDL：`DROP DATABASE`）。与 [Self::create_database]
    /// 同一套走法，破坏性更强：
    /// - PostgreSQL：走维护库（`postgres`）的独立连接，并带 `WITH (FORCE)`——
    ///   应用自己的连接池还挂着该库的连接，不带 FORCE 必然因「有人连着」失败；
    ///   项目内 sql_dump / table_copy 的删库先例同此。
    /// - MySQL：一条连接看全部库，空 db 即不切库，直接 `DROP DATABASE`；
    /// - SQL Server：先 `USE master` 再删，否则连接停在目标库上会被「正在使用」挡路；
    /// - SQLite / Access / Mongo：无服务器级删库 DDL（SQLite 删库 = 删文件，
    ///   Access 只读），报错由菜单层提示用户去文件系统删。
    pub fn drop_database(&self, name: &str) -> Result<(), String> {
        let q = self.quote(name);
        match self {
            Target::Pg { conn, params, .. } => {
                let maint = params.for_db("postgres");
                let maint_key = pg_driver::key(conn, "postgres");
                pg_driver::ensure(&maint_key, &maint)?;
                pg_driver::execute_stmt(
                    &maint_key,
                    &format!("DROP DATABASE IF EXISTS {q} WITH (FORCE)"),
                    0,
                )
                .map(|_| ())
            }
            Target::MySql { conn, .. } => {
                mysql_driver::execute_stmt(conn, "", &format!("DROP DATABASE IF EXISTS {q}"), 0)
                    .map(|_| ())
            }
            Target::SqlServer { conn, .. } => {
                sqlserver_driver::execute_stmt(
                    conn,
                    &format!("USE master; DROP DATABASE IF EXISTS {q}"),
                    0,
                )
                .map(|_| ())
            }
            Target::ClickHouse { conn, params, .. } => clickhouse_driver::execute_stmt(
                conn,
                params,
                "",
                &format!("DROP DATABASE IF EXISTS {q}"),
                0,
            )
            .map(|_| ()),
            Target::Access { .. } | Target::Sqlite { .. } | Target::Mongo { .. } => Err(
                "该连接类型不支持通过 DDL 删除库（SQLite 请到文件系统删除库文件，Access 为只读）"
                    .to_string(),
            ),
            Target::Snowflake { .. } => Err(snowflake_driver::WRITE_DENIED.to_string()),
            Target::Oracle { .. } => Err(
                "Oracle 一个连接就是一个服务，删库要 DBA 权限，daro 不提供该操作".to_string(),
            ),
        }
    }

    /// 引擎展示名（只读说明框标题用）。
    pub(crate) fn engine_label(&self) -> &'static str {
        match self {
            Target::Sqlite { .. } => "SQLite",
            Target::Access { .. } => "Access",
            Target::Pg { .. } => "PostgreSQL",
            Target::MySql { .. } => "MySQL",
            Target::SqlServer { .. } => "SQL Server",
            Target::Mongo { .. } => "MongoDB",
            Target::ClickHouse { .. } => "ClickHouse",
            Target::Snowflake { .. } => "Snowflake",
            Target::Oracle { .. } => "Oracle",
        }
    }

    /// 该落点锁定的库名（Access 没有库层，回落到空串）。
    pub(crate) fn db_name(&self) -> &str {
        match self {
            Target::Sqlite { db, .. }
            | Target::Pg { db, .. }
            | Target::MySql { db, .. }
            | Target::SqlServer { db, .. }
            | Target::Mongo { db, .. }
            | Target::ClickHouse { db, .. }
            | Target::Snowflake { db, .. }
            | Target::Oracle { db, .. } => db,
            Target::Access { .. } => "",
        }
    }

    // ── 编辑数据库（ALTER DATABASE）─────────────────────────────────
    //
    // 口径与 create_database / drop_database 完全一致：只接真能改库属性
    // 的引擎（PostgreSQL / MySQL·MariaDB / SQL Server），其余引擎没有服务器级
    // （PostgreSQL / MySQL·MariaDB / SQL Server），其余引擎没有服务器级
    // `ALTER DATABASE` 的概念（SQLite 库=文件、Access 只读、Mongo 无可改属性、
    // ClickHouse 仅限 Replicated 内部元数据、Oracle 需 DBA、Snowflake 全线禁写），
    // 一律如实返回说明，绝不放假入口或伪造成功。

    /// 读回当前库属性 + 下拉候选 + 只读事实 + 能力位，供编辑对话框预填。
    /// `supports_edit=false` 时 `facts` 仍可展示（只读说明框用）。
    pub fn db_props(&self) -> Result<DbProps, String> {
        self.ensure()?;
        match self {
            Target::Pg { conn, params, db, .. } => {
                // pg_database / 角色是集群级：连维护库 postgres 即可读全部，
                // 且改名要求不能正连在目标库上——读侧同走维护连接保持单一口径。
                let maint = params.for_db("postgres");
                let mk = pg_driver::key(conn, "postgres");
                pg_driver::ensure(&mk, &maint)?;
                let q = db.replace('\'', "''");
                let row = pg_rows(
                    &mk,
                    &format!(
                        "SELECT d.datname, pg_catalog.pg_get_userbyid(d.datdba), \
                         COALESCE(shobj_description(d.oid, 'pg_database'), ''), \
                         d.datconnlimit, d.datallowconn, \
                         pg_catalog.pg_encoding_to_char(d.encoding), d.datcollate, d.datctype \
                         FROM pg_catalog.pg_database d WHERE d.datname = '{q}'"
                    ),
                )?
                .into_iter()
                .next();
                let Some(r) = row else {
                    return Err(format!("找不到数据库「{db}」"));
                };
                let owners = pg_rows(
                    &mk,
                    "SELECT rolname FROM pg_catalog.pg_roles ORDER BY rolname",
                )?
                .into_iter()
                .filter_map(|x| x.into_iter().next())
                .collect();
                Ok(DbProps {
                    engine: "PostgreSQL",
                    supports_edit: true,
                    can_rename: true,
                    name: db.clone(),
                    owner: r.get(1).cloned().unwrap_or_default(),
                    comment: r.get(2).cloned().unwrap_or_default(),
                    conn_limit: r.get(3).cloned().unwrap_or_default(),
                    allow_conn: r.get(4).map(|v| v == "t").unwrap_or(true),
                    charset: r.get(5).cloned().unwrap_or_default(),
                    collation: r.get(6).cloned().unwrap_or_default(),
                    ctype: r.get(7).cloned().unwrap_or_default(),
                    read_only_flag: false,
                    recovery: String::new(),
                    compat: String::new(),
                    state: String::new(),
                    owners,
                    charsets: Vec::new(),
                    collations: Vec::new(),
                    recoveries: Vec::new(),
                    states: Vec::new(),
                    compats: Vec::new(),
                    facts: Vec::new(),
                })
            }
            Target::MySql { conn, db, .. } => {
                let q = db.replace('\'', "''");
                let row = mysql_rows(
                    conn,
                    "",
                    &format!(
                        "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
                         FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{q}'"
                    ),
                )?
                .into_iter()
                .next();
                let Some(r) = row else {
                    return Err(format!("找不到数据库「{db}」"));
                };
                let charsets = mysql_rows(conn, "", "SHOW CHARACTER SET")?
                    .into_iter()
                    .filter_map(|x| x.into_iter().next())
                    .collect();
                let cur_cs = r.get(0).cloned().unwrap_or_default();
                let collations = mysql_rows(
                    conn,
                    "",
                    &format!("SHOW COLLATION WHERE `Charset` = '{}'", cur_cs.replace('\'', "''")),
                )?
                    .into_iter()
                    .filter_map(|x| x.into_iter().next())
                    .collect();
                Ok(DbProps {
                    engine: "MySQL",
                    supports_edit: true,
                    can_rename: false, // MySQL 无 ALTER DATABASE RENAME
                    name: db.clone(),
                    charset: cur_cs,
                    collation: r.get(1).cloned().unwrap_or_default(),
                    collations,
                    charsets,
                    owners: Vec::new(),
                    recovery: String::new(),
                    compat: String::new(),
                    state: String::new(),
                    owner: String::new(),
                    comment: String::new(),
                    conn_limit: String::new(),
                    allow_conn: true,
                    ctype: String::new(),
                    read_only_flag: false,
                    recoveries: Vec::new(),
                    states: Vec::new(),
                    compats: Vec::new(),
                    facts: Vec::new(),
                })
            }
            Target::SqlServer { conn, db, .. } => {
                let q = db.replace('\'', "''");
                let row = mssql_rows(
                    conn,
                    &format!(
                        "SELECT collation_name, state_desc, recovery_model_desc, \
                         compatibility_level, \
                         CASE WHEN is_read_only = 1 THEN 'READ_ONLY' ELSE 'READ_WRITE' END \
                         FROM sys.databases WHERE name = '{q}'"
                    ),
                )?
                .into_iter()
                .next();
                let Some(r) = row else {
                    return Err(format!("找不到数据库「{db}」"));
                };
                // 兼容级别候选：从当前实例版本推一档上下，兜底给常见级别。
                let cur_compat: u32 =
                    r.get(3).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                let mut compats: Vec<String> =
                    [110u32, 120, 130, 140, 150, 160].iter().map(|n| n.to_string()).collect();
                if cur_compat > 0 {
                    let c = cur_compat.to_string();
                    if !compats.contains(&c) {
                        compats.push(c.clone());
                        compats.sort();
                    }
                }
                Ok(DbProps {
                    engine: "SQL Server",
                    supports_edit: true,
                    can_rename: true,
                    name: db.clone(),
                    collation: r.get(0).cloned().unwrap_or_default(), // 只读
                    state: r.get(1).cloned().unwrap_or_default(),
                    recovery: r.get(2).cloned().unwrap_or_default(),
                    compat: r.get(3).cloned().unwrap_or_default(),
                    read_only_flag: r.get(4).map(|v| v == "READ_ONLY").unwrap_or(false),
                    states: vec![
                        "ONLINE".into(),
                        "OFFLINE".into(),
                        "READ_ONLY".into(),
                        "READ_WRITE".into(),
                    ],
                    recoveries: vec!["SIMPLE".into(), "FULL".into(), "BULK_LOGGED".into()],
                    compats,
                    owners: Vec::new(),
                    charsets: Vec::new(),
                    collations: Vec::new(),
                    owner: String::new(),
                    comment: String::new(),
                    conn_limit: String::new(),
                    allow_conn: true,
                    charset: String::new(),
                    ctype: String::new(),
                    facts: Vec::new(),
                })
            }
            // 不支持改库属性的引擎：读侧也如实给出只读说明，不放假可改项。
            other => {
                let label = other.engine_label();
                let reason = match other {
                    Target::Sqlite { .. } => "SQLite 的一个库就是一个文件，没有服务器级改库属性",
                    Target::Access { .. } => "Access 连接为只读，不支持修改数据库",
                    Target::Mongo { .. } => "MongoDB 的数据库没有可修改的属性",
                    Target::ClickHouse { .. } => "ClickHouse 的 ALTER DATABASE 仅用于 Replicated 引擎内部元数据，无可编辑库属性",
                    Target::Snowflake { .. } => "daro 对 Snowflake 连接禁用写操作，不提供修改数据库",
                    Target::Oracle { .. } => "Oracle 的一个连接就是一个服务，改库需 DBA 可插拔库权限，客户端不提供",
                    _ => "该引擎不支持修改数据库属性",
                };
                Ok(DbProps {
                    engine: label,
                    supports_edit: false,
                    can_rename: false,
                    name: other.db_name().to_string(),
                    facts: vec![("说明".to_string(), reason.to_string())],
                    ..Default::default()
                })
            }
        }
    }

    /// 提交编辑：只发用户真正改动的部分（`None` 跳过），全部改动包在客户端
    /// 校验后逐条下发。改名 / 状态类走 `master`（SQL Server）或维护库（PG），
    /// 避免「正连在目标库上」被服务端挡下。
    pub fn alter_database(&self, edit: &DbEdit) -> Result<(), String> {
        self.ensure()?;
        match self {
            Target::Pg { conn, params, db, .. } => {
                let maint = params.for_db("postgres");
                let mk = pg_driver::key(conn, "postgres");
                pg_driver::ensure(&mk, &maint)?;
                let q = self.quote(db);
                // 先做非改名项，最后改名——改名后原标识符即失效。
                if let Some(owner) = &edit.owner {
                    let o = self.quote(owner);
                    pg_exec(&mk, &format!("ALTER DATABASE {q} OWNER TO {o}"))?;
                }
                if let Some(comment) = &edit.comment {
                    let c = lit(comment);
                    pg_exec(&mk, &format!("COMMENT ON DATABASE {q} IS {c}"))?;
                }
                if let Some(limit) = &edit.conn_limit {
                    let n = limit.trim();
                    if n != "-1" && !n.chars().all(|c| c.is_ascii_digit()) {
                        return Err("连接上限只能是不小于 -1 的整数".to_string());
                    }
                    pg_exec(&mk, &format!("ALTER DATABASE {q} SET CONNECTION LIMIT {n}"))?;
                }
                if let Some(allow) = edit.allow_conn {
                    let v = if allow { "true" } else { "false" };
                    pg_exec(&mk, &format!("ALTER DATABASE {q} SET ALLOW_CONNECTIONS {v}"))?;
                }
                if let Some(new) = &edit.name {
                    let nq = self.quote(new);
                    pg_exec(&mk, &format!("ALTER DATABASE {q} RENAME TO {nq}"))?;
                }
                Ok(())
            }
            Target::MySql { conn, db, .. } => {
                let q = self.quote(db);
                // MySQL 只改字符集 / 排序规则；改名不支持（已在 can_rename 标出）。
                if edit.name.as_deref().is_some_and(|n| n != db) {
                    return Err("MySQL / MariaDB 不支持通过 ALTER DATABASE 改名".to_string());
                }
                if edit.charset.is_some() || edit.collation.is_some() {
                    let mut sql = format!("ALTER DATABASE {q}");
                    if let Some(cs) = &edit.charset {
                        let cs = ident_word(cs)?;
                        sql.push_str(&format!(" CHARACTER SET {cs}"));
                    }
                    if let Some(col) = &edit.collation {
                        let col = ident_word(col)?;
                        sql.push_str(&format!(" COLLATE {col}"));
                    }
                    mysql_exec(conn, "", &sql)?;
                }
                Ok(())
            }
            Target::SqlServer { conn, db, .. } => {
                // 改名 / 状态需独占，统一从 master 发起。
                let q = self.quote(db);
                if let Some(rec) = &edit.recovery {
                    let r = ident_word(rec)?;
                    mssql_exec(conn, &format!("USE master; ALTER DATABASE {q} SET RECOVERY {r}"))?;
                }
                if let Some(compat) = &edit.compat {
                    if !compat.chars().all(|c| c.is_ascii_digit()) {
                        return Err("兼容级别只能为数字".to_string());
                    }
                    mssql_exec(
                        conn,
                        &format!("USE master; ALTER DATABASE {q} SET COMPATIBILITY_LEVEL = {compat}"),
                    )?;
                }
                if let Some(st) = &edit.state {
                    let s = match st.as_str() {
                        "ONLINE" => "ONLINE".to_string(),
                        "OFFLINE" => "OFFLINE".to_string(),
                        "READ_ONLY" => "READ_ONLY".to_string(),
                        "READ_WRITE" => "READ_WRITE".to_string(),
                        _ => return Err(format!("未知的状态「{st}」")),
                    };
                    mssql_exec(conn, &format!("USE master; ALTER DATABASE {q} SET {s}"))?;
                }
                if let Some(new) = &edit.name {
                    let nq = self.quote(new);
                    mssql_exec(conn, &format!("USE master; ALTER DATABASE {q} MODIFY NAME = {nq}"))?;
                }
                Ok(())
            }
            other => Err(non_editable_msg(other.engine_label())),
        }
    }

    /// 系统模式名单：PG 的 `public` / `information_schema` / `pg_*` 系列，
    /// SQL Server 的 `dbo` / `sys` / `INFORMATION_SCHEMA` / 固定数据库角色。
    /// 「删除模式」菜单据此置灰，[Self::drop_schema] 里再拦一道。
    pub fn is_system_schema(name: &str) -> bool {
        let n = name.trim().to_ascii_lowercase();
        matches!(
            n.as_str(),
            "public"
                | "information_schema"
                | "dbo"
                | "guest"
                | "sys"
                | "db_owner"
                | "db_accessadmin"
                | "db_securityadmin"
                | "db_ddladmin"
                | "db_backupoperator"
                | "db_datareader"
                | "db_datawriter"
                | "db_denydatareader"
                | "db_denydatawriter"
        ) || n.starts_with("pg_")
    }

    /// 删除库内的一个模式（DDL：`DROP SCHEMA`）。仅 PG / SQL Server 有独立的
    /// 模式层：
    /// - PostgreSQL：`DROP SCHEMA ... CASCADE`——确认框已告知级联后果；
    /// - SQL Server：T-SQL 没有 CASCADE 选项，模式非空时服务器报错原样透出；
    /// - MySQL / SQLite / Access / Mongo：没有独立的模式层，报错引导
    ///   （MySQL 删库走「删除数据库」）。
    /// 系统模式（见 [Self::is_system_schema]）在菜单层置灰，这里再拦一道。
    pub fn drop_schema(&self, schema: &str) -> Result<(), String> {
        if Self::is_system_schema(schema) {
            return Err("系统模式不可删除".to_string());
        }
        let q = self.quote(schema);
        match self {
            Target::Pg { .. } => {
                pg_driver::execute_stmt(&self.keyed(), &format!("DROP SCHEMA {q} CASCADE"), 0)
                    .map(|_| ())
            }
            Target::SqlServer { conn, .. } => {
                sqlserver_driver::execute_stmt(conn, &format!("DROP SCHEMA {q}"), 0).map(|_| ())
            }
            Target::Access { .. } | Target::Sqlite { .. } | Target::Mongo { .. }
            | Target::MySql { .. }
            | Target::ClickHouse { .. } => Err(
                "该连接类型没有独立的模式层（MySQL / ClickHouse 删库请用「删除数据库」）".to_string(),
            ),
            Target::Snowflake { .. } => Err(snowflake_driver::WRITE_DENIED.to_string()),
            // Oracle 的模式就是用户：删模式等于 DROP USER ... CASCADE（连带删掉
            // 该用户的全部对象），这种破坏性操作不在客户端提供
            Target::Oracle { .. } => Err(
                "Oracle 的模式就是用户，删除模式等于 DROP USER ... CASCADE，请到用户管理里操作"
                    .to_string(),
            ),
        }
    }

    /// 新建模式（DDL：`CREATE SCHEMA`），落点由构造 Target 时的库名决定。
    /// 仅 PostgreSQL / SQL Server 有独立模式层；MySQL 的一个库即一个模式（请
    /// 新建数据库），其余如实报错、不放假入口。`IF NOT EXISTS` 不加——重名让
    /// 服务端原样报错，回执更可信。
    pub fn create_schema(&self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("模式名不能为空".to_string());
        }
        let q = self.quote(name);
        match self {
            Target::Pg { .. } => pg_exec(&self.keyed(), &format!("CREATE SCHEMA {q}")),
            Target::SqlServer { conn, .. } => {
                sqlserver_driver::execute_stmt(conn, &format!("CREATE SCHEMA {q}"), 0).map(|_| ())
            }
            Target::MySql { .. } | Target::ClickHouse { .. } => Err(
                "该引擎没有独立的模式层（MySQL 的一个库即一个模式，请新建数据库）".to_string(),
            ),
            Target::Sqlite { .. } | Target::Access { .. } | Target::Mongo { .. } => {
                Err("该连接类型没有独立的模式层".to_string())
            }
            Target::Snowflake { .. } => Err(snowflake_driver::WRITE_DENIED.to_string()),
            Target::Oracle { .. } => Err(
                "Oracle 的模式就是用户，新建模式请到用户管理里创建用户".to_string(),
            ),
        }
    }

    /// 重命名模式（DDL：`ALTER SCHEMA … RENAME TO`）。仅 PostgreSQL 支持——
    /// SQL Server 没有改模式名的语法（只能新建 + 迁移对象），如实报错、留灰。
    pub fn rename_schema(&self, old: &str, new: &str) -> Result<(), String> {
        let new = new.trim();
        if new.is_empty() {
            return Err("模式名不能为空".to_string());
        }
        if Self::is_system_schema(old) {
            return Err("系统模式不可重命名".to_string());
        }
        let oq = self.quote(old);
        let nq = self.quote(new);
        match self {
            Target::Pg { .. } => {
                pg_exec(&self.keyed(), &format!("ALTER SCHEMA {oq} RENAME TO {nq}"))
            }
            Target::SqlServer { .. } => Err(
                "SQL Server 不支持重命名模式（需新建模式并迁移对象）".to_string(),
            ),
            _ => Err("该连接类型没有可重命名的独立模式层".to_string()),
        }
    }

    /// 数据库扩展清单（仅 PostgreSQL 有意义）：已安装 + 可安装两份，按名字升序。
    pub fn list_extensions(&self) -> Result<ExtensionLists, String> {
        match self {
            Target::Pg { .. } => {
                let key = self.keyed();
                let installed = pg_driver::try_list_installed_extensions(&key)?;
                let available = pg_driver::try_list_available_extensions(&key)?;
                Ok(ExtensionLists {
                    installed,
                    available,
                })
            }
            _ => Err("仅 PostgreSQL 支持数据库扩展".to_string()),
        }
    }

    /// 安装一个数据库扩展（DDL：`CREATE EXTENSION`，装在当前库）。
    /// 名字来自可安装清单，已装 / 不存在都会被服务器报错原样透出。
    pub fn create_extension(&self, name: &str) -> Result<(), String> {
        match self {
            Target::Pg { .. } => {
                let q = pg_driver::quote_ident(name);
                pg_driver::execute_stmt(&self.keyed(), &format!("CREATE EXTENSION {q}"), 0)
                    .map(|_| ())
            }
            _ => Err("仅 PostgreSQL 支持数据库扩展".to_string()),
        }
    }

    /// 卸载一个数据库扩展（DDL：`DROP EXTENSION`）。plpgsql 等核心扩展
    /// 服务器会拒绝删除，报错原样透出。
    pub fn drop_extension(&self, name: &str) -> Result<(), String> {
        match self {
            Target::Pg { .. } => {
                let q = pg_driver::quote_ident(name);
                pg_driver::execute_stmt(&self.keyed(), &format!("DROP EXTENSION {q}"), 0)
                    .map(|_| ())
            }
            _ => Err("仅 PostgreSQL 支持数据库扩展".to_string()),
        }
    }

    /// 是否适合丢到后台线程跑整段脚本。SQLite 的 `:memory:` 库只活在本进程
    /// 那条连接上，另开连接查不到内容，只能同步跑；其余远程服务器恒后台。
    pub fn background_ok(&self) -> bool {
        match self {
            Target::Sqlite { path, .. } => !sqlite_driver::is_memory_path(path),
            Target::Access { .. } | Target::Mongo { .. } => false,
            _ => true,
        }
    }

    pub fn create_job(&self) -> Job {
        match self {
            Target::Sqlite { .. } => Job::Sqlite(sqlite_driver::create_job()),
            Target::Pg { .. } => Job::Pg(pg_driver::create_job()),
            Target::MySql { params, .. } => Job::MySql(mysql_driver::create_job(params)),
            Target::ClickHouse { params, .. } => Job::ClickHouse(clickhouse_driver::create_job(params)),
            Target::Snowflake { params, .. } => Job::Snowflake(snowflake_driver::create_job(params)),
            Target::Oracle { .. } => Job::Oracle(oracle_driver::Job::new()),
            Target::SqlServer { params, .. } => {
                Job::SqlServer(sqlserver_driver::create_job(params))
            }
            Target::Access { .. } | Target::Mongo { .. } => Job::Unsupported,
        }
    }

    /// 后台跑整段脚本（自己开连接，不占用 UI 线程那条）。
    /// `continue_on_error` 对应运行下拉的「遇到错误时继续」：false 时第一条
    /// 报错就收手，后面的语句不再执行。
    /// 后台跑整段脚本。`tx` 为 `Some` 时走用户常驻事务：语句复用事务连接
    /// （与读缓存隔离），跑完把句柄原样还回（仍 open，等待用户提交 / 回滚）；
    /// 为 `None` 时按原逻辑自开连接执行。返回 `(ScriptRun, 剩余 tx 句柄)`。
    pub fn run_script(
        &self,
        job: &Job,
        stmts: &[String],
        continue_on_error: bool,
        tx: Option<TxHandle>,
    ) -> (ScriptRun, Option<TxHandle>) {
        match (self, job) {
            (Target::Sqlite { path, .. }, Job::Sqlite(j)) => sqlite_driver::run_script(
                j,
                path,
                stmts,
                sqlite_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            (Target::Pg { params, .. }, Job::Pg(j)) => pg_driver::run_script(
                j,
                params,
                stmts,
                pg_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            (Target::MySql { params, .. }, Job::MySql(j)) => mysql_driver::run_script(
                j,
                params,
                stmts,
                mysql_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            (Target::ClickHouse { db, params, .. }, Job::ClickHouse(j)) => clickhouse_driver::run_script(
                j,
                params,
                db,
                stmts,
                clickhouse_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            (Target::Snowflake { db, params, .. }, Job::Snowflake(j)) => snowflake_driver::run_script(
                j,
                params,
                db,
                stmts,
                snowflake_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            (Target::SqlServer { .. }, Job::SqlServer(j)) => {
                sqlserver_driver::run_script(
                    j,
                    stmts,
                    sqlserver_driver::QUERY_ROW_LIMIT,
                    continue_on_error,
                    tx,
                )
            }
            (Target::Oracle { params, .. }, Job::Oracle(j)) => oracle_driver::run_script(
                j,
                params,
                stmts,
                oracle_driver::QUERY_ROW_LIMIT,
                continue_on_error,
                tx,
            ),
            // Access 只读：脚本入口在功能区就被置灰，这里兜住直接调用。
            // Access 不支持事务（supports_tx == false），tx 必为 None，原样还回。
            (Target::Access { .. }, _) => (
                ScriptRun {
                    runs: Vec::new(),
                    open_error: Some("Access 连接为只读，不支持运行 SQL 脚本".to_string()),
                    cancelled: false,
                    rolled_back: false,
                    aborted_tx: false,
                    total_ms: 0,
                },
                tx,
            ),
            // 页签挂的任务和后端不配套（改过连接类型没重开）：当作没跑成
            _ => (
                ScriptRun {
                    runs: Vec::new(),
                    open_error: Some("连接类型已变更，请重新执行".to_string()),
                    cancelled: false,
                    rolled_back: false,
                    aborted_tx: false,
                    total_ms: 0,
                },
                tx,
            ),
        }
    }

    /// 同步跑完一段脚本后收尾：连接还挂在半路事务里就回滚，免得下一次取数 /
    /// 写回撞上未提交事务。PG 的脚本事务态在脚本线程里跟，UI 这条连接没有
    /// 跨语句事务，恒 false。
    pub fn rollback_open_tx(&self) -> bool {
        match self {
            Target::Sqlite { conn, .. } => {
                sqlite_driver::in_transaction(conn) && sqlite_driver::rollback_if_open(conn)
            }
            Target::Pg { .. }
            | Target::MySql { .. }
            | Target::SqlServer { .. }
            | Target::Mongo { .. }
            | Target::ClickHouse { .. }
            | Target::Snowflake { .. }
            | Target::Oracle { .. }
            | Target::Access { .. } => false,
        }
    }
}

/// 一次后台脚本的取消通道：各档的中断机制不同（SQLite 打自己那条连接，
/// PG 另开连接发 cancel 请求，MySQL 另开连接发 KILL QUERY，ClickHouse 也是
/// KILL QUERY 但按本次任务的 query_id 命中，Snowflake 按 statement handle 发
/// REST cancel，SQL Server 只在语句之间收手），
/// UI 只需要「停止」按钮点下去。
#[derive(Clone)]
pub enum Job {
    Sqlite(sqlite_driver::Job),
    Pg(pg_driver::Job),
    MySql(mysql_driver::Job),
    SqlServer(sqlserver_driver::Job),
    ClickHouse(clickhouse_driver::Job),
    Snowflake(snowflake_driver::Job),
    Oracle(oracle_driver::Job),
    /// 该引擎不支持后台脚本（MongoDB）
    Unsupported,
}

impl Job {
    /// 只置取消标志：不碰网络，UI 线程直接调用也安全。语句之间的检查靠它。
    pub fn request_stop(&self) {
        match self {
            Job::Sqlite(j) => j.request_stop(),
            Job::Pg(j) => j.request_stop(),
            Job::MySql(j) => j.request_stop(),
            Job::SqlServer(j) => j.request_stop(),
            Job::ClickHouse(j) => j.request_stop(),
            Job::Snowflake(j) => j.request_stop(),
            Job::Oracle(j) => j.request_stop(),
            Job::Unsupported => {}
        }
    }

    /// 掐断正在跑的那条语句：MySQL / PG / ClickHouse / Snowflake 要另发请求
    /// （Snowflake 是 `POST /statements/{handle}/cancel`），可能阻塞，
    /// 调用方应放到后台线程。
    pub fn interrupt(&self) {
        match self {
            Job::Sqlite(j) => j.interrupt(),
            Job::Pg(j) => j.interrupt(),
            Job::MySql(j) => j.interrupt(),
            Job::SqlServer(j) => j.interrupt(),
            Job::ClickHouse(j) => j.interrupt(),
            Job::Snowflake(j) => j.interrupt(),
            Job::Oracle(j) => j.interrupt(),
            Job::Unsupported => {}
        }
    }

    /// 置标志并中断（测试 / 同步场景用）。
    pub fn cancel(&self) {
        self.request_stop();
        self.interrupt();
    }
}

// ── 连接生命周期 ─────────────────────────────────────────────────

/// 断开 / 删除连接：关掉该连接名下的全部真库句柄（PG 是每个库各一条）。
pub fn close_connection(conn: &Connection) {
    close_named(&conn.name, conn.kind);
}

/// 按「连接名 + 引擎」关句柄：编辑连接时参数已经换过，旧句柄只能按旧名字、
/// 旧引擎找。
pub fn close_named(conn: &str, kind: DbKind) {
    match kind {
        DbKind::SQLite => sqlite_driver::close(conn),
        DbKind::Access => access_driver::close(conn),
        DbKind::PostgreSql => pg_driver::close_prefix(conn),
        DbKind::MySql | DbKind::MariaDb => mysql_driver::close(conn),
        DbKind::SqlServer => sqlserver_driver::close_prefix(conn),
        DbKind::MongoDb => mongo_driver::close(conn),
        DbKind::ClickHouse => clickhouse_driver::close(conn),
        // Snowflake 无长连接，这里只是摘掉「已探活」登记与私钥缓存
        DbKind::Snowflake => snowflake_driver::close(conn),
        DbKind::Redis => redis_driver::close(conn),
        // 表页 / 目录的共享句柄按连接名建，事务句柄带 #tx 后缀，一并摘掉
        DbKind::Oracle => oracle_driver::close_prefix(conn),
    }
}

/// 连接改名：SQLite 把活句柄跟着改名迁移；PG 的连接按「连接名 + 库」建，
/// 旧的直接关，重连时按新名字重建；MySQL 一条连接看全部库，同理关掉重建。
pub fn rename_connection(old_name: &str, new_name: &str, kind: DbKind, path: &str) {
    match kind {
        DbKind::SQLite => {
            if sqlite_driver::is_open(old_name) {
                sqlite_driver::close(old_name);
                let _ = sqlite_driver::open(new_name, path);
            }
        }
        // Access 句柄不带参数：关掉即可，下次取数按新名字惰性重开
        DbKind::Access => access_driver::close(old_name),
        DbKind::PostgreSql => pg_driver::close_prefix(old_name),
        DbKind::MySql | DbKind::MariaDb => mysql_driver::close(old_name),
        DbKind::SqlServer => sqlserver_driver::close_prefix(old_name),
        DbKind::MongoDb => mongo_driver::close(old_name),
        DbKind::ClickHouse => clickhouse_driver::close(old_name),
        DbKind::Snowflake => snowflake_driver::close(old_name),
        DbKind::Redis => redis_driver::close(old_name),
        DbKind::Oracle => oracle_driver::close_prefix(old_name),
    }
}

/// 打开连接（树上点开 / 连接对话框「确定」时）：SQLite 开文件，PG 连配置里
/// 指定的库；失败原样报出去，UI 负责上屏。
pub fn open_connection(conn: &Connection) -> Result<(), String> {
    // 演示条目不连真库：树照常展开，展开出来的清单是假数据
    if conn.demo {
        return Ok(());
    }
    match conn.kind {
        DbKind::SQLite => {
            let path = catalog::sqlite_path(conn);
            if path.is_empty() {
                return Err("连接没有库文件路径".to_string());
            }
            sqlite_driver::open(&conn.name, &path)
        }
        DbKind::Access => {
            let path = catalog::access_path(conn);
            if path.is_empty() {
                return Err("连接没有数据库文件路径".to_string());
            }
            access_driver::open(&conn.name, &path, conn_password(conn).as_deref())
        }
        DbKind::PostgreSql => {
            let params = pg_params(conn, &conn.database);
            let key = pg_driver::key(&conn.name, &params.dbname);
            pg_driver::open(&key, &params)
        }
        DbKind::MySql | DbKind::MariaDb => mysql_driver::open(&conn.name, &mysql_params(conn)),
        // ClickHouse 与 MySQL 同构：一条连接看全部库，按连接名登记
        DbKind::ClickHouse => {
            let params = clickhouse_params(conn, &conn.database);
            clickhouse_driver::open(&conn.name, &params)
        }
        DbKind::SqlServer => {
            sqlserver_driver::open(&conn.name, &sqlserver_params(conn, &conn.database))
        }
        DbKind::MongoDb => mongo_driver::open(&conn.name, &mongo_params(conn)),
        DbKind::Redis => redis_driver::open(&conn.name, &redis_params(conn)),
        DbKind::Snowflake => {
            snowflake_driver::open(&conn.name, &snowflake_params(conn, &conn.database))
        }
        DbKind::Oracle => {
            oracle_driver::open(&conn.name, &oracle_params(conn))
                .map_err(|e| oracle_driver::explain(&e.msg))
        }
    }
}

/// 「测试连接」：连上去跑一条探针语句，不注册进注册表。
pub fn probe(conn: &Connection) -> Result<(), String> {
    if conn.demo {
        return Err("这是演示连接，不连真实数据库".to_string());
    }
    match conn.kind {
        DbKind::SQLite => sqlite_driver::probe(&catalog::sqlite_path(conn)),
        DbKind::Access => {
            access_driver::probe(&catalog::access_path(conn), conn_password(conn).as_deref())
        }
        DbKind::PostgreSql => pg_driver::probe(&pg_params(conn, &conn.database)),
        DbKind::MySql | DbKind::MariaDb => mysql_driver::probe(&mysql_params(conn)),
        DbKind::SqlServer => sqlserver_driver::probe(&sqlserver_params(conn, &conn.database)),
        DbKind::MongoDb => mongo_driver::probe(&mongo_params(conn)),
        DbKind::ClickHouse => clickhouse_driver::probe(&clickhouse_params(conn, &conn.database)),
        DbKind::Redis => redis_driver::probe(&redis_params(conn)),
        DbKind::Snowflake => snowflake_driver::probe(&snowflake_params(conn, &conn.database)),
        DbKind::Oracle => {
            oracle_driver::probe(&oracle_params(conn)).map_err(|e| oracle_driver::explain(&e.msg))
        }
    }
}

/// 编辑数据库对话框的「当前属性 + 下拉候选 + 只读事实 + 能力位」。
/// 未涉及的引擎对应字段留空；`supports_edit=false` 时只有 `facts` 有内容。
#[derive(Default, Clone, Debug)]
pub struct DbProps {
    pub engine: &'static str,
    /// 该引擎是否真支持通过 ALTER DATABASE 修改属性。false → 只读说明框。
    pub supports_edit: bool,
    /// 是否支持改名（PG / SQL Server 支持，MySQL 不支持）。
    pub can_rename: bool,
    pub name: String,
    // 可编辑字段当前值
    pub owner: String,      // PG
    pub comment: String,    // PG
    pub conn_limit: String, // PG，"-1" = 不限
    pub allow_conn: bool,   // PG
    pub charset: String,    // MySQL 默认字符集 / PG 编码（只读）
    pub collation: String,  // MySQL 默认排序规则 / SQL Server 排序规则（后者只读）
    pub ctype: String,      // PG 字符分类（只读）
    pub recovery: String,   // SQL Server 恢复模型
    pub compat: String,     // SQL Server 兼容级别
    pub state: String,      // SQL Server 状态
    pub read_only_flag: bool,
    // 下拉候选
    pub owners: Vec<String>,
    pub charsets: Vec<String>,
    pub collations: Vec<String>,
    pub recoveries: Vec<String>,
    pub states: Vec<String>,
    pub compats: Vec<String>,
    /// 只读事实（标签, 值）；不支持编辑的引擎用它给说明框正文。
    pub facts: Vec<(String, String)>,
}

/// 用户提交的可改字段；`None` 表示未改动、跳过。
#[derive(Default, Clone, Debug)]
pub struct DbEdit {
    pub name: Option<String>,
    pub owner: Option<String>,
    pub comment: Option<String>,
    pub conn_limit: Option<String>,
    pub allow_conn: Option<bool>,
    pub charset: Option<String>,
    pub collation: Option<String>,
    pub recovery: Option<String>,
    pub compat: Option<String>,
    pub state: Option<String>,
}

/// 执行一条 SELECT / SHOW，取回行（列文本值）。
fn pg_rows(key: &str, sql: &str) -> Result<Vec<Vec<String>>, String> {
    Ok(pg_driver::execute_stmt(key, sql, 5000)?.select.map(|s| s.rows).unwrap_or_default())
}
fn mysql_rows(key: &str, db: &str, sql: &str) -> Result<Vec<Vec<String>>, String> {
    Ok(mysql_driver::execute_stmt(key, db, sql, 5000)?.select.map(|s| s.rows).unwrap_or_default())
}
fn mssql_rows(key: &str, sql: &str) -> Result<Vec<Vec<String>>, String> {
    Ok(sqlserver_driver::execute_stmt(key, sql, 5000)?.select.map(|s| s.rows).unwrap_or_default())
}

/// 执行一条写 / DDL，丢弃结果，只保留错误。
fn pg_exec(key: &str, sql: &str) -> Result<(), String> {
    pg_driver::execute_stmt(key, sql, 0).map(|_| ())
}
fn mysql_exec(key: &str, db: &str, sql: &str) -> Result<(), String> {
    mysql_driver::execute_stmt(key, db, sql, 0).map(|_| ())
}
fn mssql_exec(key: &str, sql: &str) -> Result<(), String> {
    sqlserver_driver::execute_stmt(key, sql, 0).map(|_| ())
}

/// 把自由文本（注释）包成单引号 SQL 字面量，内部 `'` 双写。
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 校验来自候选列表的标识符 token（字符集 / 排序规则 / 恢复模型）：仅允许
/// 字母数字下划线，挡掉任何拼接注入。
fn ident_word(s: &str) -> Result<String, String> {
    let t = s.trim();
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(t.to_string())
    } else {
        Err(format!("非法取值「{s}」"))
    }
}

fn non_editable_msg(engine: &str) -> String {
    format!("该引擎不支持修改数据库属性（详见「编辑数据库」说明）：{engine}")
}

#[cfg(test)]
mod tests_db_edit {
    use super::*;

    #[test]
    fn lit_doubles_single_quotes() {
        assert_eq!(lit("it's"), "'it''s'");
        assert_eq!(lit("plain"), "'plain'");
    }

    #[test]
    fn ident_word_rejects_injection() {
        assert_eq!(ident_word("utf8mb4").unwrap(), "utf8mb4");
        assert_eq!(ident_word("BULK_LOGGED").unwrap(), "BULK_LOGGED");
        assert!(ident_word("utf8; DROP TABLE x").is_err());
        assert!(ident_word("").is_err());
        assert!(ident_word("a b").is_err());
    }

    #[test]
    fn db_edit_defaults_all_none() {
        let e = DbEdit::default();
        assert!(e.name.is_none() && e.charset.is_none() && e.allow_conn.is_none());
    }

    fn pg_target() -> Target {
        let conn = Connection::new("sch", DbKind::PostgreSql, "h", 5432, "shop", "u", "p", "", true);
        Target::of(&conn, "shop", "").expect("PG 落点")
    }

    #[test]
    fn schema_guards_fire_before_touching_driver() {
        let tg = pg_target();
        // 空模式名：在连库前就挡下
        assert!(tg.create_schema("").is_err());
        assert!(tg.create_schema("   ").is_err());
        // 重命名：新名为空、或旧名是系统模式，都在发 DDL 前挡下
        assert!(tg.rename_schema("public", "").is_err());
        assert!(tg.rename_schema("public", "x").is_err());
    }

    #[test]
    fn sqlserver_rename_schema_is_refused() {
        let conn = Connection::new("sch", DbKind::SqlServer, "h", 1433, "shop", "u", "p", "", true);
        let tg = Target::of(&conn, "shop", "").expect("SQL Server 落点");
        // SQL Server 无 ALTER SCHEMA RENAME：非系统模式也应明确报错
        // （菜单层已置灰，这里再挡一道）
        assert!(tg.rename_schema("sales", "other").is_err());
    }

    #[test]
    fn mysql_create_schema_is_refused() {
        let conn = Connection::new("sch", DbKind::MySql, "h", 3306, "shop", "u", "p", "", true);
        let tg = Target::of(&conn, "shop", "").expect("MySQL 落点");
        // MySQL 一个库即一个模式：新建模式应报错引导去建库
        assert!(tg.create_schema("x").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 数据写回只读与「DDL 只读」是两个正交谓词：
    /// ClickHouse 写回受限但仍可下发建表 DDL；Mongo / Access / Snowflake 连 DDL 都不行；
    /// 普通可写引擎两个都放行。
    #[test]
    fn writeback_and_ddl_read_only_are_orthogonal() {
        // ClickHouse：数据写回只读，但 DDL 可下发（唯一一处两谓词取值不同）。
        assert!(is_read_only(DbKind::ClickHouse), "ClickHouse 网格写回仍只读");
        assert!(!ddl_read_only(DbKind::ClickHouse), "ClickHouse 建表 DDL 应放行");
        // 既不能写回也不能 DDL。
        for k in [DbKind::MongoDb, DbKind::Access, DbKind::Snowflake] {
            assert!(is_read_only(k) && ddl_read_only(k), "{k:?} 两个谓词都该挡住");
        }
        // 正常可写引擎：两个都不挡。
        for k in [
            DbKind::MySql,
            DbKind::MariaDb,
            DbKind::PostgreSql,
            DbKind::SQLite,
            DbKind::SqlServer,
            DbKind::Oracle,
        ] {
            assert!(!is_read_only(k) && !ddl_read_only(k), "{k:?} 可写也应可 DDL");
        }
    }

    /// MariaDB 借 MySQL 的驱动落点：注册表键必须和 MySQL 用同一个连接名（一条
    /// 句柄，不能按方言裂成两条），但 `kind()` 要读回 MariaDb——目录 SQL、
    /// 表空间面板、DDL 生成都靠这个记号分叉。
    #[test]
    fn mariadb_reuses_the_mysql_target_but_keeps_its_dialect() {
        let my = Connection::new("route-mysql", DbKind::MySql, "127.0.0.1", 0, "shop", "u", "p", "", true);
        let maria = Connection::new("route-maria", DbKind::MariaDb, "127.0.0.1", 0, "shop", "u", "p", "", true);
        let my_tg = Target::of(&my, "shop", "").expect("MySQL 该有落点");
        let maria_tg = Target::of(&maria, "shop", "").expect("MariaDB 该有落点");
        assert!(matches!(my_tg, Target::MySql { .. }));
        assert!(matches!(maria_tg, Target::MySql { .. }), "MariaDB 不该另开一个落点");
        assert_eq!(my_tg.kind(), DbKind::MySql);
        assert_eq!(maria_tg.kind(), DbKind::MariaDb);
        assert_eq!(my_tg.keyed(), "route-mysql");
        assert_eq!(maria_tg.keyed(), "route-maria");
        assert!(mysql_params(&maria).mariadb);
        assert!(!mysql_params(&my).mariadb);
        // 端口留空按 3306 兜底，两种方言同口
        assert_eq!(mysql_params(&maria).port, 3306);
    }

    /// 空闲期被服务端掐掉（防火墙超时、实例重启、连接被 DBA kill）：点一次
    /// 刷新就该自己重连上取到数，而不是先报一次「取数失败」再等第二下。
    #[test]
    #[ignore = "打 datawalk 开发库，需要网络可达"]
    fn one_refresh_recovers_after_the_server_drops_the_idle_conn() {
        let Some((_guard, params)) = pg_driver::tests::pg_fixture() else {
            eprintln!("[backend] skip：读不到 datawalk 连接串");
            return;
        };
        let target = Target::Pg {
            conn: "真机测试-重连".to_string(),
            db: pg_driver::tests::TEST_DB.to_string(),
            schema: "public".to_string(),
            params: params.clone(),
        };
        let fetch = || target.select_table("member", None, &[], 0, 10);
        fetch().expect("开场取数应该是活的");

        // 另开一条到 postgres 库的连接，把测试库上的会话全部踢掉
        let kicker = pg_driver::key("pg-kicker-backend", "postgres");
        pg_driver::ensure(&kicker, &params.for_db("postgres")).expect("连 postgres 库失败");
        pg_driver::execute_stmt(
            &kicker,
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{db}' AND pid <> pg_backend_pid()",
                db = pg_driver::tests::TEST_DB
            ),
            1,
        )
        .expect("踢不掉占用测试库的会话");
        pg_driver::close(&kicker);

        let r = fetch();
        assert!(r.is_ok(), "连接被掐后一次刷新就该取到数：{:?}", r.err());
        pg_driver::close(&pg_driver::key("真机测试-重连", pg_driver::tests::TEST_DB));
    }
}
