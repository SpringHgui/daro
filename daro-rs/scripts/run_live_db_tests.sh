#!/usr/bin/env bash
# One-shot runner for the "live DB" #[ignore] tests (SQL Server + Oracle).
# Linux/CI mirror of run_live_db_tests.ps1. Bring up docker DBs (start existing or
# run new), seed fixtures, run the ignored cases with --nocapture, then FAIL if any
# case printed its own "[xxx] skip" marker (skipped != passed -> no fake green).
#
# Exit: 0 all ran & passed; 2 some case skipped (unverified); 1 a case failed.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

MSSQL_NAME="${MSSQL_NAME:-daro-mssql}";  MSSQL_PORT="${MSSQL_PORT:-14330}"; MSSQL_PWD="${DARO_MSSQL_PWD:-Daro!Test2026}"
ORA_NAME="${ORA_NAME:-daro-oracle-test}"; ORA_PORT="${ORA_PORT:-1521}";      ORA_USER="${DARO_ORA_USER:-daro}"; ORA_PWD="${DARO_ORA_PWD:-DaroApp88}"

export DARO_MSSQL_HOST="${DARO_MSSQL_HOST:-127.0.0.1}"
export DARO_MSSQL_PORT="${DARO_MSSQL_PORT:-$MSSQL_PORT}"
export DARO_MSSQL_DB="${DARO_MSSQL_DB:-daro_test}"
export DARO_MSSQL_USER="${DARO_MSSQL_USER:-sa}"
export DARO_MSSQL_PWD="${DARO_MSSQL_PWD:-$MSSQL_PWD}"
export DARO_MSSQL_SCHEMA="${DARO_MSSQL_SCHEMA:-dbo}"
export DARO_MSSQL_DST_SCHEMA="${DARO_MSSQL_DST_SCHEMA:-dst}"
export DARO_ORA_HOST="${DARO_ORA_HOST:-127.0.0.1}"
export DARO_ORA_PORT="${DARO_ORA_PORT:-$ORA_PORT}"
export DARO_ORA_SERVICE="${DARO_ORA_SERVICE:-FREEPDB1}"
export DARO_ORA_USER="${DARO_ORA_USER:-$ORA_USER}"
export DARO_ORA_PWD="${DARO_ORA_PWD:-$ORA_PWD}"
export DARO_ORA_SCHEMA="${DARO_ORA_SCHEMA:-DARO}"

start_or_run() {
  local name="$1"; shift
  if docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
    echo "[db] start $name"; docker start "$name" >/dev/null
  else
    echo "[db] run $name"; docker run "$@"
  fi
}

start_or_run "$MSSQL_NAME" -d --name "$MSSQL_NAME" -p "${MSSQL_PORT}:1433" \
  -e ACCEPT_EULA=Y -e "MSSQL_SA_PASSWORD=$MSSQL_PWD" -e MSSQL_PID=developer \
  mcr.microsoft.com/mssql/server:2022-latest
start_or_run "$ORA_NAME" -d --name "$ORA_NAME" -p "${ORA_PORT}:1521" \
  -e "ORACLE_PWD=$ORA_PWD" -e "APP_USER=$ORA_USER" -e "APP_USER_PASSWORD=$ORA_PWD" \
  docker.io/gvenzl/oracle-free:23-slim

mssql_sql() { docker exec "$MSSQL_NAME" /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P "$MSSQL_PWD" -No "$@"; }

# ---- wait ready ----
for i in $(seq 1 40); do mssql_sql -Q "SELECT 1" >/dev/null 2>&1 && { echo "[db] sqlserver ready"; break; }; sleep 3; done
for i in $(seq 1 80); do docker logs "$ORA_NAME" 2>&1 | grep -qE 'DATABASE IS READY TO USE|Completed runtime setup' && { echo "[db] oracle ready"; break; }; sleep 3; done

# ---- seed (idempotent) ----
seed_mssql() {
  mssql_sql -Q "IF DB_ID('daro_test') IS NULL CREATE DATABASE daro_test;" >/dev/null 2>&1
  mssql_sql -d daro_test -Q "SET NOCOUNT ON;
IF OBJECT_ID('dbo.orders') IS NOT NULL DROP TABLE dbo.orders;
IF OBJECT_ID('dbo.customers') IS NOT NULL DROP TABLE dbo.customers;
IF OBJECT_ID('dst.orders') IS NOT NULL DROP TABLE dst.orders;
IF OBJECT_ID('dst.customers') IS NOT NULL DROP TABLE dst.customers;
IF OBJECT_ID('dst.only_dst') IS NOT NULL DROP TABLE dst.only_dst;
CREATE TABLE dbo.customers(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name nvarchar(50) NOT NULL, email nvarchar(120) NULL UNIQUE, score decimal(10,2) NOT NULL DEFAULT 0);
CREATE TABLE dbo.orders(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, customer_id int NOT NULL, note nvarchar(max) NULL, created datetime2(3) NOT NULL DEFAULT SYSUTCDATETIME(), CONSTRAINT fk_order_customer FOREIGN KEY (customer_id) REFERENCES dbo.customers(id) ON DELETE CASCADE, CONSTRAINT ck_order_pos CHECK (customer_id > 0));
CREATE INDEX ix_order_customer ON dbo.orders(customer_id);" >/dev/null 2>&1
  mssql_sql -d daro_test -Q "CREATE OR ALTER VIEW dbo.v_customers AS SELECT id, name FROM dbo.customers;" >/dev/null 2>&1
  mssql_sql -d daro_test -Q "EXEC('CREATE OR ALTER TRIGGER dbo.trg_order_touch ON dbo.orders AFTER INSERT AS BEGIN SET NOCOUNT ON; END;')" >/dev/null 2>&1
  mssql_sql -d daro_test -Q "SET NOCOUNT ON;
IF SCHEMA_ID('dst') IS NULL EXEC('CREATE SCHEMA dst');
CREATE TABLE dst.customers(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name nvarchar(80) NOT NULL, score decimal(12,2) NOT NULL DEFAULT 0);
CREATE TABLE dst.only_dst(x int NOT NULL);" >/dev/null 2>&1
  mssql_sql -d daro_test -Q "CREATE OR ALTER VIEW dst.v_customers AS SELECT id FROM dst.customers;" >/dev/null 2>&1
  echo "[seed] sqlserver done"
}
seed_oracle() {
  cat > /tmp/ora_seed.sql <<SQL
ALTER SESSION SET CURRENT_SCHEMA = $DARO_ORA_SCHEMA;
BEGIN EXECUTE IMMEDIATE 'DROP TABLE orders purge'; EXCEPTION WHEN OTHERS THEN NULL; END;
/
BEGIN EXECUTE IMMEDIATE 'DROP TABLE customers purge'; EXCEPTION WHEN OTHERS THEN NULL; END;
/
CREATE TABLE customers(id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name VARCHAR2(50) NOT NULL, email VARCHAR2(120), score NUMBER(10,2) DEFAULT 0 NOT NULL)
/
ALTER TABLE customers ADD CONSTRAINT uq_cust_email UNIQUE (email)
/
CREATE TABLE orders(id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, customer_id NUMBER NOT NULL, note VARCHAR2(200), created TIMESTAMP DEFAULT SYSTIMESTAMP NOT NULL, CONSTRAINT fk_order_customer FOREIGN KEY (customer_id) REFERENCES customers(id) ON DELETE CASCADE, CONSTRAINT ck_order_pos CHECK (customer_id > 0))
/
CREATE INDEX ix_order_customer ON orders(customer_id)
/
CREATE OR REPLACE VIEW v_customers AS SELECT id, name FROM customers
/
CREATE OR REPLACE TRIGGER trg_order_touch AFTER INSERT ON orders FOR EACH ROW BEGIN NULL; END;
/
EXIT
SQL
  docker exec -i "$ORA_NAME" bash -c "sqlplus -S $DARO_ORA_USER/$DARO_ORA_PWD@//localhost:$DARO_ORA_PORT/$DARO_ORA_SERVICE" < /tmp/ora_seed.sql >/dev/null 2>&1
  echo "[seed] oracle done"
}
[ "${NO_SEED:-0}" = "1" ] || { seed_mssql; seed_oracle; }

LOG=/tmp/daro_live_test.log
cargo test --bin daro-rs -- --ignored \
  structure_compare::tests::sqlserver_real_compare_self_matches \
  structure_compare::tests::sqlserver_real_compare_reports_differences \
  structure_compare::tests::oracle_real_compare_self_matches \
  data_transfer::tests::sqlserver_real_table_data_transfer \
  data_transfer::tests::sqlserver_real_transfer_auto_create \
  --test-threads=1 --nocapture 2>&1 | tee "$LOG"
cargo_exit=${PIPESTATUS[0]}

skips=0
grep -qE '\[mssql\] skip'      "$LOG" && { echo "skip: sqlserver_self"; skips=$((skips+1)); }
grep -qE '\[mssql-diff\] skip' "$LOG" && { echo "skip: sqlserver_diff"; skips=$((skips+1)); }
grep -qE '\[oracle\] skip'     "$LOG" && { echo "skip: oracle_self"; skips=$((skips+1)); }
grep -qE '\[dt\] skip'         "$LOG" && { echo "skip: transfer"; skips=$((skips+1)); }
passed=$(grep -cE '^test .* \.\.\. ok' "$LOG")
total=5

echo "-------- summary --------"
echo "cargo exit=$cargo_exit  passed=$passed/$total  skipped=$skips"
if [ "$cargo_exit" -ne 0 ]; then echo "RESULT: FAIL"; exit 1; fi
if [ "$skips" -gt 0 ]; then echo "RESULT: PARTIAL-SKIP (unverified)"; exit 2; fi
if [ "$passed" -lt "$total" ]; then echo "RESULT: UNDER-RUN"; exit 2; fi
echo "RESULT: PASS"; exit 0
