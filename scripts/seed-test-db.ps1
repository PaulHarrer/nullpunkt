<#
.SYNOPSIS
Seeds a PostgreSQL database with test tables, fields and rows for manually testing Nullpunkt.

.DESCRIPTION
Creates the target schema (default: nullpunkt_test) together with the tables
customers, products, orders, order_items and all_types, the order_summary view
and the order_status enum type. The tables cover many PostgreSQL data types,
primary keys, foreign keys, unique, check and default constraints, an index,
table and column comments, and NULL values.

The script is idempotent. Existing objects are kept (CREATE ... IF NOT EXISTS)
and existing tables are truncated (RESTART IDENTITY CASCADE) before rows are
inserted, so running it again does not duplicate data. With -Drop the schema is
dropped (CASCADE) and everything is recreated from scratch.

All rows are generated inside PostgreSQL with generate_series, random() and
md5(); no per-row PowerShell loops are used. The script needs psql.exe and a
database with UTF8 encoding (for the emoji and other Unicode sample values).

The password is only passed to psql through $env:PGPASSWORD for the duration of
the run (the previous value is restored afterwards) and is never printed.

.PARAMETER DbHost
PostgreSQL server host name or IP address. Default: localhost.

.PARAMETER Port
PostgreSQL server port (1-65535). Default: 5432.

.PARAMETER Database
Target database name. Default: postgres.

.PARAMETER User
PostgreSQL user name. Default: postgres.

.PARAMETER Password
Password as a SecureString. If omitted, the script uses $env:PGPASSWORD when it
is set; otherwise it prompts for the password with Read-Host -AsSecureString.

.PARAMETER Schema
Target schema for all test objects. Must match ^[A-Za-z_][A-Za-z0-9_]*$.
Default: nullpunkt_test.

.PARAMETER Rows
Scale for the largest table (orders). Must be at least 1. customers gets about
Rows/10 rows (at least 1), order_items about 2-3 rows per order, while products
always gets 200 rows and all_types 50 rows. Default: 1000.

.PARAMETER Drop
Drops the target schema first (DROP SCHEMA ... CASCADE) and recreates all
objects from scratch instead of truncating the existing tables.

.PARAMETER PsqlPath
Optional explicit path to psql.exe. If omitted, psql is looked up on PATH and
then under C:\Program Files\PostgreSQL\<version>\bin (highest version first).

.EXAMPLE
pwsh ./scripts/seed-test-db.ps1
Connects to localhost:5432, database postgres, user postgres, prompts for the
password and seeds 1000 orders into schema nullpunkt_test.

.EXAMPLE
./scripts/seed-test-db.ps1 -Database mydb -Rows 100000 -Drop
Drops schema nullpunkt_test in database mydb and recreates it with 100000
orders; host, port and user keep their defaults.

.EXAMPLE
./scripts/seed-test-db.ps1 -DbHost 127.0.0.1 -Port 5433 -Database testdb -User tester -Schema demo -Rows 5000
Seeds 5000 orders into schema demo on a non-default server, port, database and
user.

.EXAMPLE
./scripts/seed-test-db.ps1 -PsqlPath 'C:\Program Files\PostgreSQL\18\bin\psql.exe'
Uses an explicit psql.exe instead of searching PATH or Program Files.
#>

[CmdletBinding()]
param(
    [string]$DbHost = 'localhost',

    [ValidateRange(1, 65535)]
    [int]$Port = 5432,

    [string]$Database = 'postgres',

    [string]$User = 'postgres',

    [SecureString]$Password,

    [string]$Schema = 'nullpunkt_test',

    [ValidateRange(1, 2147483647)]
    [int]$Rows = 1000,

    [switch]$Drop,

    [string]$PsqlPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

function ConvertFrom-SecureStringPlain {
    param(
        [Parameter(Mandatory = $true)]
        [SecureString]$Secure
    )

    $bstr = [System.Runtime.InteropServices.Marshal]::SecureStringToBSTR($Secure)
    try {
        return [System.Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)
    }
    finally {
        [System.Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
    }
}

function Resolve-PsqlExecutable {
    param(
        [string]$ExplicitPath
    )

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "psql.exe was not found at the path given with -PsqlPath: '$ExplicitPath'."
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    $onPath = Get-Command -Name 'psql' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -ne $onPath) {
        return $onPath.Source
    }

    $base = Join-Path -Path $env:ProgramFiles -ChildPath 'PostgreSQL'
    if (Test-Path -LiteralPath $base -PathType Container) {
        $installDirs = @(Get-ChildItem -LiteralPath $base -Directory -ErrorAction SilentlyContinue)
        $sortedDirs = $installDirs | Sort-Object -Property @{
            Expression = {
                $version = $null
                if ([version]::TryParse($_.Name, [ref]$version)) { $version } else { [version]'0.0' }
            }
        } -Descending

        foreach ($dir in $sortedDirs) {
            $candidate = Join-Path -Path (Join-Path -Path $dir.FullName -ChildPath 'bin') -ChildPath 'psql.exe'
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                return $candidate
            }
        }
    }

    throw "psql.exe was not found. Add PostgreSQL's bin directory to PATH, pass -PsqlPath <path\to\psql.exe>, or install PostgreSQL under '$base'."
}

# ---------------------------------------------------------------------------
# Build SQL
# ---------------------------------------------------------------------------

$customerCount = [Math]::Max(1, [int][Math]::Floor($Rows / 10))
$productCount = 200

$dropSql = ''
if ($Drop) {
    $dropSql = 'DROP SCHEMA IF EXISTS __SCHEMA__ CASCADE;'
}

$truncateSql = ''
if (-not $Drop) {
    $truncateSql = @'
-- Kept existing tables (idempotent rerun): clear them so rows are not duplicated.
TRUNCATE TABLE
    __SCHEMA__.order_items,
    __SCHEMA__.orders,
    __SCHEMA__.products,
    __SCHEMA__.customers,
    __SCHEMA__.all_types
RESTART IDENTITY CASCADE;
'@
}

$sqlTemplate = @'
-- Nullpunkt test data, generated by scripts/seed-test-db.ps1
-- Single transaction: either everything is applied or nothing is.
BEGIN;

SET LOCAL client_min_messages = warning;

__DROP__

CREATE SCHEMA IF NOT EXISTS __SCHEMA__;

-- Enum used by orders.status; created only when it does not exist yet.
DO $do$
BEGIN
    CREATE TYPE __SCHEMA__.order_status AS ENUM ('pending', 'paid', 'shipped', 'cancelled');
EXCEPTION
    WHEN duplicate_object THEN NULL;
END
$do$;

-- ---------------------------------------------------------------------------
-- Tables
-- ---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS __SCHEMA__.customers (
    id           integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email        text NOT NULL UNIQUE,
    full_name    text NOT NULL,
    country      char(2),
    is_active    boolean NOT NULL DEFAULT true,
    birth_date   date,
    credit_limit numeric(12,2) NOT NULL DEFAULT 0 CHECK (credit_limit >= 0),
    created_at   timestamptz NOT NULL DEFAULT now(),
    tags         text[],
    metadata     jsonb
);

COMMENT ON TABLE __SCHEMA__.customers IS 'Test customers for manually testing Nullpunkt';
COMMENT ON COLUMN __SCHEMA__.customers.email IS 'Unique login e-mail address';
COMMENT ON COLUMN __SCHEMA__.customers.tags IS 'Free-form tags; NULL for some customers';
COMMENT ON COLUMN __SCHEMA__.customers.metadata IS 'Arbitrary JSONB attributes (source, score, vip, campaigns, note)';

CREATE TABLE IF NOT EXISTS __SCHEMA__.products (
    id          integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    sku         varchar(32) NOT NULL UNIQUE,
    name        text NOT NULL,
    description text,
    price       numeric(10,2) NOT NULL CHECK (price >= 0),
    stock       integer NOT NULL DEFAULT 0,
    weight_kg   real,
    rating      double precision,
    uuid        uuid NOT NULL DEFAULT gen_random_uuid(),
    image       bytea
);

COMMENT ON TABLE __SCHEMA__.products IS 'Test products with a generated UUID and an optional binary image';
COMMENT ON COLUMN __SCHEMA__.products.description IS 'Short or very long text; NULL for some products';
COMMENT ON COLUMN __SCHEMA__.products.uuid IS 'Defaults to gen_random_uuid()';
COMMENT ON COLUMN __SCHEMA__.products.image IS 'Small fake binary payload; NULL for some products';

CREATE TABLE IF NOT EXISTS __SCHEMA__.orders (
    id               bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    customer_id      integer NOT NULL REFERENCES __SCHEMA__.customers (id) ON DELETE RESTRICT,
    status           __SCHEMA__.order_status NOT NULL DEFAULT 'pending',
    ordered_at       timestamp NOT NULL DEFAULT now(),
    total            numeric(12,2) NOT NULL DEFAULT 0 CHECK (total >= 0),
    note             text,
    shipping_address jsonb
);

CREATE INDEX IF NOT EXISTS idx_orders_customer_id ON __SCHEMA__.orders (customer_id);

COMMENT ON TABLE __SCHEMA__.orders IS 'Test orders referencing customers, with enum status and JSONB shipping address';
COMMENT ON COLUMN __SCHEMA__.orders.status IS 'Order lifecycle: pending, paid, shipped or cancelled';
COMMENT ON COLUMN __SCHEMA__.orders.note IS 'Optional customer note; NULL for some orders';

CREATE TABLE IF NOT EXISTS __SCHEMA__.order_items (
    order_id   bigint NOT NULL REFERENCES __SCHEMA__.orders (id) ON DELETE CASCADE,
    product_id integer NOT NULL REFERENCES __SCHEMA__.products (id) ON DELETE RESTRICT,
    quantity   smallint NOT NULL CHECK (quantity > 0),
    unit_price numeric(10,2) NOT NULL CHECK (unit_price >= 0),
    PRIMARY KEY (order_id, product_id)
);

COMMENT ON TABLE __SCHEMA__.order_items IS 'Order line items with composite primary key (order_id, product_id)';

CREATE TABLE IF NOT EXISTS __SCHEMA__.all_types (
    id                integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    smallint_val      smallint,
    integer_val       integer,
    bigint_val        bigint,
    numeric_val       numeric(18,6),
    real_val          real,
    double_val        double precision,
    money_val         money,
    boolean_val       boolean,
    char_val          char(5),
    varchar_val       varchar(50),
    text_val          text,
    bytea_val         bytea,
    date_val          date,
    time_val          time,
    timetz_val        timetz,
    timestamp_val     timestamp,
    timestamptz_val   timestamptz,
    interval_val      interval,
    uuid_val          uuid,
    json_val          json,
    jsonb_val         jsonb,
    inet_val          inet,
    cidr_val          cidr,
    macaddr_val       macaddr,
    point_val         point,
    int4range_val     int4range,
    tsvector_val      tsvector,
    xml_val           xml,
    int_array         integer[],
    text_array        text[]
);

COMMENT ON TABLE __SCHEMA__.all_types IS 'One column per PostgreSQL data type; row 50 has NULL in every nullable column';
COMMENT ON COLUMN __SCHEMA__.all_types.text_val IS 'Ordinary text, multi-line text, Unicode/emoji text and a very long value';
COMMENT ON COLUMN __SCHEMA__.all_types.text_array IS 'Text arrays including empty, NULL-element and Unicode variants';

-- ---------------------------------------------------------------------------
-- View
-- ---------------------------------------------------------------------------

CREATE OR REPLACE VIEW __SCHEMA__.order_summary AS
SELECT
    c.id AS customer_id,
    c.full_name AS customer_name,
    count(o.id) AS order_count,
    COALESCE(sum(o.total), 0)::numeric(14,2) AS revenue
FROM __SCHEMA__.customers c
LEFT JOIN __SCHEMA__.orders o ON o.customer_id = c.id
GROUP BY c.id, c.full_name;

COMMENT ON VIEW __SCHEMA__.order_summary IS 'Per-customer order count and revenue';

-- ---------------------------------------------------------------------------
-- Idempotent reruns: clear existing rows and restart identity sequences
-- ---------------------------------------------------------------------------

__TRUNCATE__

-- ---------------------------------------------------------------------------
-- Rows
-- ---------------------------------------------------------------------------

-- customers: about Rows / 10 rows (at least 1)
INSERT INTO __SCHEMA__.customers (email, full_name, country, is_active, birth_date, credit_limit, created_at, tags, metadata)
SELECT
    'customer' || g || '@example.' || (ARRAY['com', 'org', 'net', 'io'])[1 + (g % 4)],
    (ARRAY['Anna', 'Benedikt', 'Chloe', 'Dmitri', 'Elena', 'Farid', 'Greta', 'Hiro', 'Ines', 'Jonas'])[1 + (g % 10)]
        || ' ' ||
    (ARRAY['Mueller', 'Schmidt', 'Rossi', 'Tanaka', 'Novak', 'Garcia', 'Kowalski', 'Dubois', 'Larsen', 'Okafor'])[1 + ((g::bigint * 7) % 10)::int],
    (ARRAY['DE', 'AT', 'CH', 'FR', 'IT', 'US', 'GB', 'JP', 'BR', 'NG'])[1 + ((g::bigint * 3) % 10)::int],
    (g % 5) <> 0,
    CASE WHEN g % 23 = 0 THEN NULL ELSE DATE '1960-01-01' + ((g::bigint * 97) % 16000)::int END,
    (500 + ((g::bigint * 137) % 19500))::numeric(12,2),
    TIMESTAMPTZ '2025-01-01 09:00:00+00' + (g % 600) * INTERVAL '1 day' + ((g::bigint * 31) % 86400) * INTERVAL '1 second',
    CASE
        WHEN g % 4 = 0 THEN NULL
        WHEN g % 4 = 1 THEN ARRAY['newsletter']
        WHEN g % 4 = 2 THEN ARRAY['newsletter', 'vip']
        ELSE ARRAY['beta', 'gift', 'wholesale']
    END,
    CASE
        WHEN g % 13 = 0 THEN NULL
        ELSE jsonb_build_object(
            'source', (ARRAY['web', 'import', 'api', 'manual'])[1 + (g % 4)],
            'score', (g * 13) % 100,
            'vip', (g % 7) = 0,
            'campaigns', jsonb_build_array('spring', 'autumn'),
            'note', CASE WHEN g % 11 = 0 THEN NULL ELSE 'note ' || g END
        )
    END
FROM generate_series(1, __CUSTOMERS__) AS g;

-- products: 200 rows
INSERT INTO __SCHEMA__.products (sku, name, description, price, stock, weight_kg, rating, image)
SELECT
    'SKU-' || lpad(g::text, 5, '0'),
    (ARRAY['Wireless', 'Portable', 'Compact', 'Industrial', 'Smart', 'Eco', 'Pro', 'Mini', 'Ultra', 'Classic'])[1 + ((g::bigint * 3) % 10)::int]
        || ' ' ||
    (ARRAY['Keyboard', 'Mouse', 'Monitor', 'Hub', 'Cable', 'Lamp', 'Speaker', 'Sensor', 'Adapter', 'Stand'])[1 + (g % 10)]
        || ' ' ||
    (ARRAY['X', 'V2', 'Pro', 'Max', 'Lite'])[1 + ((g::bigint * 7) % 5)::int],
    CASE
        WHEN g % 9 = 0 THEN NULL
        WHEN g % 5 = 0 THEN repeat('Long description for product ' || g || '. ', 80)
            || E'Second paragraph after a blank line.\nIt contains "double quotes", ''single quotes'', a tab\tand a backslash \\.'
        ELSE 'Short description for product ' || g || '.'
    END,
    CASE
        WHEN g % 50 = 0 THEN 0.00
        ELSE ((500 + ((g::bigint * 373) % 99500))::numeric / 100)::numeric(10,2)
    END,
    (g * 17) % 500,
    (((g * 7) % 2500)::real / 100),
    CASE WHEN g % 10 = 0 THEN NULL ELSE ((10 + ((g * 17) % 41))::double precision / 10) END,
    CASE WHEN g % 4 = 0 THEN NULL ELSE decode(md5('image-' || g) || md5('payload-' || g), 'hex') END
FROM generate_series(1, __PRODUCTS__) AS g;

-- orders: Rows rows (total per order is an arbitrary amount, not the item sum)
INSERT INTO __SCHEMA__.orders (customer_id, status, ordered_at, total, note, shipping_address)
SELECT
    1 + ((g - 1) % __CUSTOMERS__),
    (CASE
        WHEN g % 10 < 4 THEN 'paid'
        WHEN g % 10 < 6 THEN 'shipped'
        WHEN g % 10 < 8 THEN 'pending'
        ELSE 'cancelled'
    END)::__SCHEMA__.order_status,
    TIMESTAMP '2025-06-01 08:00:00' + (g % 500) * INTERVAL '1 day' + ((g::bigint * 37) % 86400) * INTERVAL '1 second',
    ((1000 + ((g::bigint * 97) % 50000))::numeric / 100)::numeric(12,2),
    CASE
        WHEN g % 3 = 0 THEN NULL
        WHEN g % 11 = 0 THEN E'Customer note with "double quotes",\nmultiple lines,\nand unicode: ' || chr(252) || ' ' || chr(8364) || ' ' || chr(128512)
        ELSE 'Standard order ' || g
    END,
    CASE
        WHEN g % 17 = 0 THEN NULL
        ELSE jsonb_build_object(
            'street', (100 + (g % 9900))::text || ' ' || (ARRAY['Main St', 'Oak Ave', 'Elm Street', 'Park Road', 'River Lane'])[1 + ((g::bigint * 3) % 5)::int],
            'city', (ARRAY['Berlin', 'Munich', 'Hamburg', 'Cologne', 'Vienna', 'Zurich', 'Paris'])[1 + ((g::bigint * 5) % 7)::int],
            'zip', lpad(((g::bigint * 7919) % 100000)::text, 5, '0'),
            'country', (ARRAY['DE', 'AT', 'CH', 'FR'])[1 + (g % 4)],
            'geo', jsonb_build_object('lat', 47.0 + (g % 10), 'lng', 6.0 + (g % 15))
        )
    END
FROM generate_series(1, __ROWS__) AS g;

-- order_items: 2 or 3 items per order; product ids are distinct within an order
-- (97 is coprime to the product count 200), so the composite PK never collides.
INSERT INTO __SCHEMA__.order_items (order_id, product_id, quantity, unit_price)
SELECT
    o.id,
    p.id,
    (1 + ((o.id * 7 + k.i * 3) % 5))::smallint,
    p.price
FROM __SCHEMA__.orders o
CROSS JOIN LATERAL generate_series(0, 1 + (o.id % 2)::int) AS k(i)
JOIN __SCHEMA__.products p ON p.id = 1 + ((o.id * 31 + k.i * 97) % __PRODUCTS__)::int;

-- all_types: 50 rows, one per data type; row 50 has NULL in every nullable column
INSERT INTO __SCHEMA__.all_types (
    smallint_val, integer_val, bigint_val, numeric_val, real_val, double_val, money_val,
    boolean_val, char_val, varchar_val, text_val, bytea_val, date_val, time_val, timetz_val,
    timestamp_val, timestamptz_val, interval_val, uuid_val, json_val, jsonb_val, inet_val,
    cidr_val, macaddr_val, point_val, int4range_val, tsvector_val, xml_val, int_array, text_array
)
SELECT
    CASE WHEN g = 50 THEN NULL ELSE ((g * 31) % 200 - 100)::smallint END,
    CASE WHEN g = 50 THEN NULL ELSE (g * 123457) - 3000000 END,
    CASE WHEN g = 50 THEN NULL ELSE (g::bigint - 25) * 123456789012 END,
    CASE WHEN g = 50 THEN NULL ELSE ((g * 1234567)::numeric / 1000000) * (CASE WHEN g % 2 = 0 THEN -1 ELSE 1 END) END,
    CASE WHEN g = 50 THEN NULL ELSE (((g * 37) % 1000)::real / 8) END,
    CASE WHEN g = 50 THEN NULL ELSE (g::double precision * 3.141592653589793) - 50.5 END,
    CASE WHEN g = 50 THEN NULL ELSE ((((g * 12345) - 250000)::numeric) / 100)::money END,
    CASE WHEN g = 50 THEN NULL ELSE (g % 3 = 0) END,
    CASE WHEN g = 50 THEN NULL WHEN g % 2 = 0 THEN 'ab' WHEN g % 3 = 0 THEN 'xyz' ELSE 'q' END,
    CASE WHEN g = 50 OR g % 10 = 0 THEN NULL ELSE 'varchar value #' || g || ' - "quoted" & <tag>' END,
    CASE
        WHEN g = 50 OR g = 45 THEN NULL
        WHEN g = 40 THEN repeat('Very long text value for Nullpunkt tests. ', 400)
        WHEN g % 7 = 0 THEN E'Line one\nLine two\twith tab, ''single'' and "double" quotes, a backslash \\ and a dollar sign $.'
        WHEN g % 11 = 0 THEN 'Unicode: ' || chr(252) || chr(246) || chr(228) || chr(223) || ' ' || chr(8364) || ' ' || chr(169) || ' ' || chr(128512) || chr(128640) || ' ' || chr(26085) || chr(26412) || chr(35486) || ' ' || chr(1055) || chr(1088) || chr(1080) || chr(1074) || chr(1077) || chr(1090)
        ELSE 'Plain text value for row ' || g
    END,
    CASE WHEN g = 50 OR g % 10 = 0 THEN NULL ELSE decode(md5('all-types-' || g) || '00ff10', 'hex') END,
    CASE WHEN g = 50 THEN NULL ELSE DATE '1970-01-01' + (g * 397) END,
    CASE WHEN g = 50 THEN NULL ELSE (TIME '00:00:00' + ((g * 3723) % 86400) * INTERVAL '1 second')::time END,
    CASE
        WHEN g = 50 THEN NULL
        ELSE (((TIME '00:00:00' + ((g * 2711) % 57600) * INTERVAL '1 second')::text)
            || (CASE WHEN g % 3 = 0 THEN '+02' WHEN g % 3 = 1 THEN '-05' ELSE '+00' END))::timetz
    END,
    CASE WHEN g = 50 THEN NULL ELSE TIMESTAMP '2025-01-01 00:00:00' + ((g * 1234567) % 16000000) * INTERVAL '1 second' END,
    CASE WHEN g = 50 THEN NULL ELSE TIMESTAMPTZ '2025-01-01 00:00:00+00' + ((g * 2345678) % 16000000) * INTERVAL '1 second' END,
    CASE WHEN g = 50 THEN NULL ELSE make_interval(days => g, hours => (g * 3) % 24, mins => (g * 7) % 60, secs => ((g * 11) % 60)::double precision) END,
    CASE WHEN g = 50 THEN NULL ELSE md5('all-types-' || g)::uuid END,
    CASE
        WHEN g = 50 OR g % 10 = 0 THEN NULL
        ELSE json_build_object(
            'id', g,
            'name', 'Row ' || g,
            'quote', 'She said "hello" and ''goodbye''',
            'unicode', chr(252) || chr(8364) || chr(128512),
            'active', (g % 2 = 0),
            'tags', json_build_array('alpha', 'beta', 'gamma'),
            'nested', json_build_object('level', 1, 'ok', true)
        )
    END,
    CASE
        WHEN g = 50 THEN NULL
        ELSE jsonb_build_object(
            'id', g,
            'price', round((g * 1.5)::numeric, 2),
            'flags', jsonb_build_array(true, false, NULL),
            'tags', jsonb_build_array(NULL, 'x'),
            'empty', jsonb_build_object(),
            'unicode', chr(252) || 'nicode ' || chr(128640),
            'text', 'line1' || chr(10) || 'line2 with "quotes"'
        )
    END,
    CASE
        WHEN g = 50 THEN NULL
        WHEN g % 5 = 0 THEN ('2001:db8::' || to_hex(g))::inet
        WHEN g % 7 = 0 THEN ('192.168.' || (g % 250) || '.0/24')::inet
        ELSE ('10.0.' || (g % 250) || '.' || (1 + (g * 7) % 250))::inet
    END,
    CASE
        WHEN g = 50 THEN NULL
        WHEN g % 4 = 0 THEN ('2001:db8:' || to_hex(g) || '::/48')::cidr
        ELSE ('10.' || ((g * 3) % 200) || '.0.0/16')::cidr
    END,
    CASE WHEN g = 50 THEN NULL ELSE ('08:00:2b:' || lpad(to_hex(g % 256), 2, '0') || ':' || lpad(to_hex((g * 7) % 256), 2, '0') || ':' || lpad(to_hex((g * 13) % 256), 2, '0'))::macaddr END,
    CASE WHEN g = 50 THEN NULL ELSE point(((g - 25) * 1.5)::double precision, (10.5 - g * 0.75)::double precision) END,
    CASE WHEN g = 50 THEN NULL WHEN g % 9 = 0 THEN int4range(g, g) ELSE int4range(g, g + (g % 7) + 1, '[]') END,
    CASE WHEN g = 50 THEN NULL ELSE to_tsvector('english'::regconfig, 'Row ' || g || ': The quick brown fox jumps over the lazy dog.') END,
    CASE
        WHEN g = 50 THEN NULL
        WHEN g % 2 = 0 THEN xmlcomment('row ' || g || ' - <not markup>')
        ELSE xmlelement(name "row", xmlattributes(g AS id, (g % 2 = 0) AS even), 'Item <' || g || '> & "more"')
    END,
    CASE
        WHEN g = 50 THEN NULL
        WHEN g % 8 = 0 THEN ARRAY[]::integer[]
        WHEN g % 6 = 0 THEN ARRAY[g, NULL, -g]::integer[]
        ELSE ARRAY[g, g * 2, -g, g * g]
    END,
    CASE
        WHEN g = 50 THEN NULL
        WHEN g % 5 = 0 THEN ARRAY['row ' || g, 'with ''quote''', 'line1' || chr(10) || 'line2', chr(252) || 'nicode ' || chr(128512)]
        WHEN g % 7 = 0 THEN ARRAY[NULL, 'only text', NULL]::text[]
        ELSE ARRAY['plain ' || g, 'alpha', 'beta']
    END
FROM generate_series(1, 50) AS g;

COMMIT;
'@

$sql = $sqlTemplate.
    Replace('__DROP__', $dropSql).
    Replace('__TRUNCATE__', $truncateSql).
    Replace('__CUSTOMERS__', [string]$customerCount).
    Replace('__PRODUCTS__', [string]$productCount).
    Replace('__ROWS__', [string]$Rows).
    Replace('__SCHEMA__', $Schema)

$summaryTemplate = @'
SELECT 'customers', count(*) FROM __SCHEMA__.customers
UNION ALL SELECT 'products', count(*) FROM __SCHEMA__.products
UNION ALL SELECT 'orders', count(*) FROM __SCHEMA__.orders
UNION ALL SELECT 'order_items', count(*) FROM __SCHEMA__.order_items
UNION ALL SELECT 'all_types', count(*) FROM __SCHEMA__.all_types
UNION ALL SELECT 'order_summary (view)', count(*) FROM __SCHEMA__.order_summary
'@

$summarySql = $summaryTemplate.Replace('__SCHEMA__', $Schema)

# ---------------------------------------------------------------------------
# Run psql: password is set only for the psql calls and restored in finally
# ---------------------------------------------------------------------------

$hadPgPassword = Test-Path -Path 'Env:PGPASSWORD'
$previousPgPassword = $env:PGPASSWORD
$exitCode = 0
$tmpFile = $null
$plainPassword = $null

try {
    # Validate inputs before anything touches the database or prompts for a password.
    if ([string]::IsNullOrWhiteSpace($DbHost)) {
        throw '-DbHost must not be empty.'
    }
    if ([string]::IsNullOrWhiteSpace($Database)) {
        throw '-Database must not be empty.'
    }
    if ([string]::IsNullOrWhiteSpace($User)) {
        throw '-User must not be empty.'
    }
    if ($Schema -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') {
        throw "Invalid -Schema '$Schema': only letters, digits and underscores are allowed, and the name must not start with a digit."
    }

    # Resolve the password (never printed) without touching $env:PGPASSWORD yet.
    if ($null -ne $Password -and $Password.Length -gt 0) {
        $plainPassword = ConvertFrom-SecureStringPlain -Secure $Password
    }
    elseif (-not [string]::IsNullOrEmpty($env:PGPASSWORD)) {
        $plainPassword = $env:PGPASSWORD
    }
    else {
        $promptText = "Password for PostgreSQL user '$User' at $($DbHost):$Port"
        $entered = Read-Host -Prompt $promptText -AsSecureString
        $plainPassword = ConvertFrom-SecureStringPlain -Secure $entered
    }

    $psqlExe = Resolve-PsqlExecutable -ExplicitPath $PsqlPath

    $tmpFile = Join-Path -Path $env:TEMP -ChildPath ('nullpunkt-seed-' + [guid]::NewGuid().ToString('N') + '.sql')
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($tmpFile, $sql, $utf8NoBom)

    $env:PGPASSWORD = $plainPassword

    Write-Host "Seeding schema '$Schema' in $($DbHost):$Port / database '$Database' ($Rows order rows) ..." -ForegroundColor Cyan
    Write-Host "psql: $psqlExe" -ForegroundColor DarkGray

    $seedArgs = @(
        '-X', '-q', '-w',
        '-v', 'ON_ERROR_STOP=1',
        '-h', $DbHost, '-p', "$Port", '-U', $User, '-d', $Database,
        '-f', $tmpFile
    )
    # Native stderr must not become a terminating error before $LASTEXITCODE is checked.
    $previousEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $psqlExe @seedArgs
        $seedExitCode = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousEap
    }
    if ($seedExitCode -ne 0) {
        throw "psql failed with exit code $seedExitCode; the transaction was rolled back and no changes were committed."
    }

    $summaryArgs = @(
        '-X', '-q', '-w', '-t', '-A', '-F', '|',
        '-h', $DbHost, '-p', "$Port", '-U', $User, '-d', $Database,
        '-c', $summarySql
    )
    $ErrorActionPreference = 'Continue'
    try {
        $summaryLines = @(& $psqlExe @summaryArgs)
        $summaryExitCode = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousEap
    }
    if ($summaryExitCode -ne 0) {
        throw "psql failed to read the row counts (exit code $summaryExitCode)."
    }

    Write-Host ''
    Write-Host 'Seed complete.' -ForegroundColor Green
    Write-Host "  Target : $($DbHost):$Port / database '$Database' / schema '$Schema'" -ForegroundColor Green
    Write-Host '  Rows   :' -ForegroundColor Green
    foreach ($line in $summaryLines) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line -split '\|', 2
        if ($parts.Count -eq 2) {
            Write-Host ('    {0,-22} {1}' -f $parts[0], $parts[1]) -ForegroundColor Green
        }
        else {
            Write-Host "    $line" -ForegroundColor Green
        }
    }
}
catch {
    Write-Host "Error: $($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
finally {
    if ($hadPgPassword) {
        $env:PGPASSWORD = $previousPgPassword
    }
    else {
        Remove-Item -Path 'Env:PGPASSWORD' -ErrorAction SilentlyContinue
    }

    if ($null -ne $tmpFile -and (Test-Path -LiteralPath $tmpFile)) {
        Remove-Item -LiteralPath $tmpFile -Force -ErrorAction SilentlyContinue
    }

    $plainPassword = $null
}

exit $exitCode
