#requires -Version 5.1
<#
One-shot runner for the structure-sync "live DB" #[ignore] tests (SQL Server + Oracle).

Does three things:
  1) Bring up local docker DBs (start a same-named container if it exists, else run one), wait until ready;
  2) Idempotently seed fixtures (a source schema + a differing target schema with tables/views/triggers).
     Without data, a self-compare "connects but has no objects" = fake green;
  3) cargo test -- --ignored <the two real-db cases> --nocapture, then grep the tests' own
     "[xxx] skip" markers. A hit means that case never actually connected/ran -> exit non-zero,
     so "skipped" is never reported as "passed".

Exit codes: 0 = all really ran and passed; 2 = some case skipped (unverified); 1 = a case failed.

Overridable via env (defaults match the local docker containers):
  DARO_MSSQL_HOST/PORT/DB/USER/PWD/SCHEMA/DST_SCHEMA
  DARO_ORA_HOST/PORT/SERVICE/USER/PWD/SCHEMA
#>
[CmdletBinding()]
param(
    [switch]$NoSeed,      # skip seeding (use when the DBs already hold data)
    [switch]$BuildOnly    # only compile the test binary (CI cache warm-up), do not run
)

# Native tools (docker/cargo) write normal chatter to stderr; PS 5.1 would promote
# that to a terminating error under Stop. Keep going and drive decisions off exit codes.
$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot   # daro-rs/

# ---- defaults (match the ready-made containers in this repo) ----
$MssqlName = 'daro-mssql';       $MssqlPort = 14330; $MssqlPwd = 'Daro!Test2026'
$OraName   = 'daro-oracle-test'; $OraPort   = 1521;  $OraAppUser = 'daro'; $OraAppPwd = 'DaroApp88'

function Set-Default($name, $val) {
    if (-not [Environment]::GetEnvironmentVariable($name)) {
        [Environment]::SetEnvironmentVariable($name, $val)
    }
}
Set-Default 'DARO_MSSQL_HOST' '127.0.0.1'
Set-Default 'DARO_MSSQL_PORT' "$MssqlPort"
Set-Default 'DARO_MSSQL_DB'   'daro_test'
Set-Default 'DARO_MSSQL_USER' 'sa'
Set-Default 'DARO_MSSQL_PWD'  $MssqlPwd
Set-Default 'DARO_MSSQL_SCHEMA' 'dbo'
Set-Default 'DARO_MSSQL_DST_SCHEMA' 'dst'
Set-Default 'DARO_ORA_HOST' '127.0.0.1'
Set-Default 'DARO_ORA_PORT' "$OraPort"
Set-Default 'DARO_ORA_SERVICE' 'FREEPDB1'
Set-Default 'DARO_ORA_USER' $OraAppUser
Set-Default 'DARO_ORA_PWD' $OraAppPwd
Set-Default 'DARO_ORA_SCHEMA' 'DARO'

function Have-Container($name) {
    (docker ps -a --format '{{.Names}}' 2>$null) -contains $name
}
function Start-Or-Run($name, [scriptblock]$run) {
    if (Have-Container $name) {
        Write-Host "[db] start $name"
        docker start $name | Out-Null
    } else {
        Write-Host "[db] run $name (no container, creating one)"
        & $run
    }
}

# ---- bring up ----
Start-Or-Run $MssqlName {
    docker run -d --name $MssqlName -p "${MssqlPort}:1433" `
        -e 'ACCEPT_EULA=Y' -e "MSSQL_SA_PASSWORD=$MssqlPwd" -e 'MSSQL_PID=developer' `
        mcr.microsoft.com/mssql/server:2022-latest
}
Start-Or-Run $OraName {
    docker run -d --name $OraName -p "${OraPort}:1521" `
        -e "ORACLE_PWD=$OraAppPwd" -e "APP_USER=$OraAppUser" -e "APP_USER_PASSWORD=$OraAppPwd" `
        docker.io/gvenzl/oracle-free:23-slim
}

# ---- wait for readiness ----
function Wait-Mssql {
    for ($i = 1; $i -le 40; $i++) {
        docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -Q "SELECT 1" 2>$null | Out-Null
        if ($LASTEXITCODE -eq 0) { Write-Host "[db] sqlserver ready (${i} attempts)"; return $true }
        Start-Sleep -Seconds 3
    }
    Write-Host "[db] sqlserver NOT ready" -ForegroundColor Red; return $false
}
function Wait-Oracle {
    for ($i = 1; $i -le 80; $i++) {
        $log = docker logs $OraName 2>&1 | Out-String
        if ($log -match 'DATABASE IS READY TO USE|Completed runtime setup') { Write-Host "[db] oracle ready (${i} attempts)"; return $true }
        Start-Sleep -Seconds 3
    }
    Write-Host "[db] oracle NOT ready" -ForegroundColor Red; return $false
}
$mssqlReady = Wait-Mssql
$oraReady   = Wait-Oracle

# ---- seed (idempotent) ----
function Seed-Mssql {
    $mk = "IF DB_ID('daro_test') IS NULL CREATE DATABASE daro_test;"
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -Q $mk 2>&1 | Out-Null
    $tbl = @"
SET NOCOUNT ON;
IF OBJECT_ID('dbo.orders') IS NOT NULL DROP TABLE dbo.orders;
IF OBJECT_ID('dbo.customers') IS NOT NULL DROP TABLE dbo.customers;
IF OBJECT_ID('dst.orders') IS NOT NULL DROP TABLE dst.orders;
IF OBJECT_ID('dst.customers') IS NOT NULL DROP TABLE dst.customers;
IF OBJECT_ID('dst.only_dst') IS NOT NULL DROP TABLE dst.only_dst;
CREATE TABLE dbo.customers(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name nvarchar(50) NOT NULL, email nvarchar(120) NULL UNIQUE, score decimal(10,2) NOT NULL DEFAULT 0);
CREATE TABLE dbo.orders(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, customer_id int NOT NULL, note nvarchar(max) NULL, created datetime2(3) NOT NULL DEFAULT SYSUTCDATETIME(), CONSTRAINT fk_order_customer FOREIGN KEY (customer_id) REFERENCES dbo.customers(id) ON DELETE CASCADE, CONSTRAINT ck_order_pos CHECK (customer_id > 0));
CREATE INDEX ix_order_customer ON dbo.orders(customer_id);
"@
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -d daro_test -Q $tbl 2>&1 | Out-Null
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -d daro_test -Q "CREATE OR ALTER VIEW dbo.v_customers AS SELECT id, name FROM dbo.customers;" 2>&1 | Out-Null
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -d daro_test -Q "EXEC('CREATE OR ALTER TRIGGER dbo.trg_order_touch ON dbo.orders AFTER INSERT AS BEGIN SET NOCOUNT ON; END;')" 2>&1 | Out-Null
    $dst = @"
SET NOCOUNT ON;
IF SCHEMA_ID('dst') IS NULL EXEC('CREATE SCHEMA dst');
CREATE TABLE dst.customers(id int IDENTITY(1,1) NOT NULL PRIMARY KEY, name nvarchar(80) NOT NULL, score decimal(12,2) NOT NULL DEFAULT 0);
CREATE TABLE dst.only_dst(x int NOT NULL);
"@
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -d daro_test -Q $dst 2>&1 | Out-Null
    docker exec $MssqlName /opt/mssql-tools18/bin/sqlcmd -S localhost -U sa -P $MssqlPwd -No -d daro_test -Q "CREATE OR ALTER VIEW dst.v_customers AS SELECT id FROM dst.customers;" 2>&1 | Out-Null
    Write-Host "[seed] sqlserver fixtures ready (dbo + dst)"
}

function Seed-Oracle {
    $schema = $env:DARO_ORA_SCHEMA; $user = $env:DARO_ORA_USER; $pwd = $env:DARO_ORA_PWD
    $svc = $env:DARO_ORA_SERVICE; $port = $env:DARO_ORA_PORT
    $sql = @"
ALTER SESSION SET CURRENT_SCHEMA = $schema;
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
"@
    $tmp = Join-Path $env:TEMP 'daro_ora_seed.sql'
    Set-Content -Path $tmp -Value $sql -Encoding ascii
    Get-Content $tmp | docker exec -i $OraName bash -c "sqlplus -S $user/$pwd@//localhost:$port/$svc" 2>&1 | Out-Null
    Write-Host "[seed] oracle fixtures ready ($schema)"
}

if (-not $NoSeed) {
    if ($mssqlReady) { Seed-Mssql }
    if ($oraReady)   { Seed-Oracle }
}

if ($BuildOnly) {
    Push-Location $repo
    try { cargo test --bin daro-rs --no-run; exit $LASTEXITCODE } finally { Pop-Location }
}

# ---- run + fake-green detection ----
Push-Location $repo
$logFile = Join-Path $env:TEMP 'daro_live_test.log'
try {
    cargo test --bin daro-rs -- --ignored `
        structure_compare::tests::sqlserver_real_compare_self_matches `
        structure_compare::tests::sqlserver_real_compare_reports_differences `
        structure_compare::tests::oracle_real_compare_self_matches `
        data_transfer::tests::sqlserver_real_table_data_transfer `
        data_transfer::tests::sqlserver_real_transfer_auto_create `
        --test-threads=1 --nocapture *>&1 | Tee-Object -FilePath $logFile
    $cargoExit = $LASTEXITCODE
} finally { Pop-Location }

$log = Get-Content $logFile -Raw -ErrorAction SilentlyContinue
if ($null -eq $log) { $log = '' }

$skips = @()
if ($log -match '\[mssql\] skip')      { $skips += 'sqlserver_self' }
if ($log -match '\[mssql-diff\] skip') { $skips += 'sqlserver_diff' }
if ($log -match '\[oracle\] skip')     { $skips += 'oracle_self' }
if ($log -match '\[dt\] skip')         { $skips += 'transfer' }

$passed = ([regex]::Matches($log, '(?m)^test .* \.\.\. ok')).Count
$total = 5

Write-Host ""
Write-Host "-------- structure-sync + transfer live DB summary --------" -ForegroundColor Cyan
Write-Host "cargo exit   : $cargoExit"
Write-Host "passed(ok)   : $passed / $total"
if ($skips.Count) { Write-Host "skipped(unv) : $($skips -join ', ')" -ForegroundColor Yellow } else { Write-Host "skipped(unv) : none" }

if ($cargoExit -ne 0) { Write-Host "RESULT: FAIL" -ForegroundColor Red; exit 1 }
if ($skips.Count -gt 0) { Write-Host "RESULT: PARTIAL-SKIP (some case never connected)" -ForegroundColor Yellow; exit 2 }
if ($passed -lt $total) { Write-Host "RESULT: UNDER-RUN ($passed/$total)" -ForegroundColor Yellow; exit 2 }
Write-Host "RESULT: PASS (all live cases verified)" -ForegroundColor Green; exit 0
