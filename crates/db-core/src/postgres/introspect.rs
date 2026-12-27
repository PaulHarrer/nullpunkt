//! PostgreSQL catalog (`pg_catalog`) introspection.
//!
//! All user-supplied values (schema, table names) are passed as bound
//! parameters (`$1`, `$2`); no user input is ever concatenated into SQL here.
//! Catalog tables and functions are referenced with an explicit `pg_catalog.`
//! prefix so a session `search_path` can never redirect introspection to
//! objects in another schema.

use tokio_postgres::Client;
use tokio_postgres::Error as PgError;

use crate::model::{
    ColumnInfo, ForeignKeyInfo, IndexInfo, SchemaInfo, TableInfo, TableKind, TableSchema,
};

/// A resolved relation: its OID plus basic info.
#[derive(Debug, Clone)]
pub(crate) struct TableMeta {
    pub oid: u32,
    pub info: TableInfo,
}

const RELKINDS: &str = "('r', 'p', 'v', 'm', 'f')";

/// On-disk size expression for a `pg_class` row aliased `c`.
///
/// Tables and materialized views use `pg_total_relation_size`. Partitioned
/// tables have no storage of their own: their size is the sum over every
/// descendant partition, found with a recursive CTE over `pg_inherits` (rather
/// than `pg_partition_tree`, which needs PostgreSQL 12+). Views and foreign
/// tables have no local relation size.
const SIZE_BYTES_SQL: &str = "CASE \
     WHEN c.relkind IN ('r', 'm') THEN pg_catalog.pg_total_relation_size(c.oid) \
     WHEN c.relkind = 'p' THEN ( \
         WITH RECURSIVE tree(relid) AS ( \
             SELECT c.oid \
             UNION ALL \
             SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN tree t ON i.inhparent = t.relid \
         ) \
         SELECT sum(pg_catalog.pg_total_relation_size(tree.relid))::bigint FROM tree \
     ) \
     ELSE NULL::bigint \
 END AS size_bytes";

/// System schema predicate, matching `pg_catalog`, `information_schema`,
/// `pg_toast*` and `pg_temp_*` (which includes `pg_toast_temp_*`).
const IS_SYSTEM_SCHEMA: &str = "n.nspname IN ('pg_catalog', 'information_schema') \
     OR n.nspname LIKE 'pg\\_toast%' \
     OR n.nspname LIKE 'pg\\_temp\\_%'";

/// List schemas. System schemas are only returned when `include_system` is true.
pub(crate) async fn list_schemas(
    client: &Client,
    include_system: bool,
) -> Result<Vec<SchemaInfo>, PgError> {
    let sql = format!(
        "SELECT n.nspname::text AS name, \
                pg_catalog.pg_get_userbyid(n.nspowner)::text AS owner, \
                ({IS_SYSTEM_SCHEMA}) AS is_system \
         FROM pg_catalog.pg_namespace n \
         WHERE $1 OR NOT ({IS_SYSTEM_SCHEMA}) \
         ORDER BY n.nspname"
    );
    let rows = client.query(sql.as_str(), &[&include_system]).await?;
    let mut schemas = Vec::with_capacity(rows.len());
    for row in &rows {
        schemas.push(SchemaInfo {
            name: row.try_get::<_, String>("name")?,
            owner: row.try_get::<_, Option<String>>("owner")?,
            is_system: row.try_get::<_, bool>("is_system")?,
        });
    }
    Ok(schemas)
}

fn table_kind(relkind: &str) -> TableKind {
    match relkind {
        "r" => TableKind::Table,
        "p" => TableKind::PartitionedTable,
        "v" => TableKind::View,
        "m" => TableKind::MaterializedView,
        // The catalog queries filter relkind IN ('r','p','v','m','f'), so only
        // foreign tables ('f') remain here.
        _ => TableKind::ForeignTable,
    }
}

/// List relations in `schema`, ordered by name.
pub(crate) async fn list_tables(client: &Client, schema: &str) -> Result<Vec<TableInfo>, PgError> {
    let sql = format!(
        "SELECT c.relname::text AS name, \
                c.relkind::text AS relkind, \
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END AS estimated_rows, \
                {SIZE_BYTES_SQL}, \
                pg_catalog.obj_description(c.oid, 'pg_class') AS comment \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind IN {RELKINDS} \
         ORDER BY c.relname"
    );
    let rows = client.query(sql.as_str(), &[&schema]).await?;
    let mut tables = Vec::with_capacity(rows.len());
    for row in &rows {
        let relkind: String = row.try_get("relkind")?;
        tables.push(TableInfo {
            schema: schema.to_string(),
            name: row.try_get("name")?,
            kind: table_kind(&relkind),
            estimated_rows: row.try_get("estimated_rows")?,
            size_bytes: row.try_get("size_bytes")?,
            comment: row.try_get("comment")?,
        });
    }
    Ok(tables)
}

/// Resolve a relation by schema and name; `None` when it does not exist (or is
/// not one of table / partitioned table / view / materialized view / foreign table).
pub(crate) async fn find_table(
    client: &Client,
    schema: &str,
    name: &str,
) -> Result<Option<TableMeta>, PgError> {
    let sql = format!(
        "SELECT c.oid, \
                c.relkind::text AS relkind, \
                n.nspname::text AS schema, \
                c.relname::text AS name, \
                CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END AS estimated_rows, \
                {SIZE_BYTES_SQL}, \
                pg_catalog.obj_description(c.oid, 'pg_class') AS comment \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN {RELKINDS}"
    );
    let row = client.query_opt(sql.as_str(), &[&schema, &name]).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let relkind: String = row.try_get("relkind")?;
    let info = TableInfo {
        schema: row.try_get("schema")?,
        name: row.try_get("name")?,
        kind: table_kind(&relkind),
        estimated_rows: row.try_get("estimated_rows")?,
        size_bytes: row.try_get("size_bytes")?,
        comment: row.try_get("comment")?,
    };
    Ok(Some(TableMeta {
        oid: row.try_get("oid")?,
        info,
    }))
}

/// Primary-key column names in key order.
pub(crate) async fn fetch_primary_key(client: &Client, oid: u32) -> Result<Vec<String>, PgError> {
    let rows = client
        .query(
            "SELECT a.attname::text AS name \
             FROM pg_catalog.pg_constraint con \
             CROSS JOIN LATERAL pg_catalog.unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum \
             WHERE con.conrelid = $1 AND con.contype = 'p' \
             ORDER BY k.ord",
            &[&oid],
        )
        .await?;
    let mut pk = Vec::with_capacity(rows.len());
    for row in &rows {
        pk.push(row.try_get::<_, String>("name")?);
    }
    Ok(pk)
}

fn identity_label(raw: Option<String>) -> Option<String> {
    raw.map(|value| match value.as_str() {
        "a" => "ALWAYS".to_string(),
        "d" => "BY DEFAULT".to_string(),
        other => other.to_string(),
    })
}

fn generated_label(raw: Option<String>) -> Option<String> {
    raw.map(|value| match value.as_str() {
        "s" => "STORED".to_string(),
        "v" => "VIRTUAL".to_string(),
        other => other.to_string(),
    })
}

/// Non-dropped user columns in attribute order. `is_primary_key` is left
/// `false`; callers fill it in from [`fetch_primary_key`].
pub(crate) async fn fetch_columns(client: &Client, oid: u32) -> Result<Vec<ColumnInfo>, PgError> {
    let rows = client
        .query(
            "SELECT a.attnum::int4 AS ordinal, \
                    a.attname::text AS name, \
                    pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type, \
                    NOT a.attnotnull AS nullable, \
                    pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_expr, \
                    NULLIF(a.attidentity::text, '') AS identity, \
                    NULLIF(a.attgenerated::text, '') AS generated, \
                    pg_catalog.col_description(a.attrelid, a.attnum) AS comment \
             FROM pg_catalog.pg_attribute a \
             LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
             WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            &[&oid],
        )
        .await?;
    let mut columns = Vec::with_capacity(rows.len());
    for row in &rows {
        columns.push(ColumnInfo {
            ordinal: row.try_get("ordinal")?,
            name: row.try_get("name")?,
            data_type: row.try_get("data_type")?,
            nullable: row.try_get("nullable")?,
            default: row.try_get("default_expr")?,
            is_primary_key: false,
            identity: identity_label(row.try_get("identity")?),
            generated: generated_label(row.try_get("generated")?),
            comment: row.try_get("comment")?,
        });
    }
    Ok(columns)
}

/// Indexes on a relation (primary key first, then by index name).
pub(crate) async fn fetch_indexes(client: &Client, oid: u32) -> Result<Vec<IndexInfo>, PgError> {
    let rows = client
        .query(
            "SELECT ic.relname::text AS name, \
                    am.amname::text AS method, \
                    i.indisunique AS is_unique, \
                    i.indisprimary AS is_primary, \
                    pg_catalog.pg_get_indexdef(i.indexrelid) AS definition, \
                    ARRAY( \
                        SELECT pg_catalog.pg_get_indexdef(i.indexrelid, k.ord, true) \
                        FROM pg_catalog.generate_series(1, i.indnkeyatts) AS k(ord) \
                        ORDER BY k.ord \
                    )::text[] AS columns \
             FROM pg_catalog.pg_index i \
             JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
             JOIN pg_catalog.pg_am am ON am.oid = ic.relam \
             WHERE i.indrelid = $1 \
             ORDER BY i.indisprimary DESC, ic.relname",
            &[&oid],
        )
        .await?;
    let mut indexes = Vec::with_capacity(rows.len());
    for row in &rows {
        indexes.push(IndexInfo {
            name: row.try_get("name")?,
            columns: row.try_get("columns")?,
            is_unique: row.try_get("is_unique")?,
            is_primary: row.try_get("is_primary")?,
            method: row.try_get("method")?,
            definition: row.try_get("definition")?,
        });
    }
    Ok(indexes)
}

fn fk_action(code: &str) -> String {
    match code {
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        // 'a' and anything unexpected: PostgreSQL's default.
        _ => "NO ACTION",
    }
    .to_string()
}

/// Foreign-key constraints of a relation, ordered by constraint name.
pub(crate) async fn fetch_foreign_keys(
    client: &Client,
    oid: u32,
) -> Result<Vec<ForeignKeyInfo>, PgError> {
    let rows = client
        .query(
            "SELECT con.conname::text AS name, \
                    ARRAY( \
                        SELECT a.attname::text \
                        FROM pg_catalog.unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) \
                        JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum \
                        ORDER BY k.ord \
                    )::text[] AS columns, \
                    rn.nspname::text AS ref_schema, \
                    rc.relname::text AS ref_table, \
                    ARRAY( \
                        SELECT a.attname::text \
                        FROM pg_catalog.unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord) \
                        JOIN pg_catalog.pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum \
                        ORDER BY k.ord \
                    )::text[] AS ref_columns, \
                    con.confupdtype::text AS on_update, \
                    con.confdeltype::text AS on_delete \
             FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class rc ON rc.oid = con.confrelid \
             JOIN pg_catalog.pg_namespace rn ON rn.oid = rc.relnamespace \
             WHERE con.conrelid = $1 AND con.contype = 'f' \
             ORDER BY con.conname",
            &[&oid],
        )
        .await?;
    let mut fks = Vec::with_capacity(rows.len());
    for row in &rows {
        let on_update: String = row.try_get("on_update")?;
        let on_delete: String = row.try_get("on_delete")?;
        fks.push(ForeignKeyInfo {
            name: row.try_get("name")?,
            columns: row.try_get("columns")?,
            referenced_schema: row.try_get("ref_schema")?,
            referenced_table: row.try_get("ref_table")?,
            referenced_columns: row.try_get("ref_columns")?,
            on_update: fk_action(&on_update),
            on_delete: fk_action(&on_delete),
        });
    }
    Ok(fks)
}

/// Complete schema of a relation, or `None` when it does not exist.
pub(crate) async fn get_table_schema(
    client: &Client,
    schema: &str,
    name: &str,
) -> Result<Option<TableSchema>, PgError> {
    let Some(meta) = find_table(client, schema, name).await? else {
        return Ok(None);
    };
    let primary_key = fetch_primary_key(client, meta.oid).await?;
    let mut columns = fetch_columns(client, meta.oid).await?;
    for column in &mut columns {
        column.is_primary_key = primary_key.contains(&column.name);
    }
    let indexes = fetch_indexes(client, meta.oid).await?;
    let foreign_keys = fetch_foreign_keys(client, meta.oid).await?;
    Ok(Some(TableSchema {
        table: meta.info,
        columns,
        primary_key,
        indexes,
        foreign_keys,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relkind_mapping() {
        assert_eq!(table_kind("r"), TableKind::Table);
        assert_eq!(table_kind("p"), TableKind::PartitionedTable);
        assert_eq!(table_kind("v"), TableKind::View);
        assert_eq!(table_kind("m"), TableKind::MaterializedView);
        assert_eq!(table_kind("f"), TableKind::ForeignTable);
    }

    #[test]
    fn fk_actions_and_labels() {
        assert_eq!(fk_action("a"), "NO ACTION");
        assert_eq!(fk_action("r"), "RESTRICT");
        assert_eq!(fk_action("c"), "CASCADE");
        assert_eq!(fk_action("n"), "SET NULL");
        assert_eq!(fk_action("d"), "SET DEFAULT");
        assert_eq!(fk_action("?"), "NO ACTION");

        assert_eq!(identity_label(None), None);
        assert_eq!(identity_label(Some("a".into())), Some("ALWAYS".into()));
        assert_eq!(identity_label(Some("d".into())), Some("BY DEFAULT".into()));
        assert_eq!(generated_label(None), None);
        assert_eq!(generated_label(Some("s".into())), Some("STORED".into()));
        assert_eq!(generated_label(Some("v".into())), Some("VIRTUAL".into()));
    }
}
