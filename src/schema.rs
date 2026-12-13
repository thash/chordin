//! The table under test: read from a CREATE TABLE statement, described by clickhouse-local,
//! and rebuilt with a different ORDER BY for every trial.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::local::{Local, Mode};
use crate::sql;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    /// Empty, DEFAULT, MATERIALIZED, ALIAS or EPHEMERAL.
    pub default_kind: String,
    pub default_expression: String,
    /// Empty or the whole `CODEC(...)` clause.
    pub compression_codec: String,
}

impl Column {
    /// Columns that receive values from the sample file.
    pub fn is_stored_input(&self) -> bool {
        self.default_kind.is_empty() || self.default_kind == "DEFAULT"
    }

    /// Whether the column can stand alone as a sorting key expression. `nullable_key` says
    /// that the table has `allow_nullable_key = 1`, which lets a Nullable column into a key.
    pub fn can_be_key(&self, nullable_key: bool) -> bool {
        if self.default_kind == "ALIAS" || self.default_kind == "EPHEMERAL" {
            return false;
        }
        let inner = self
            .type_name
            .strip_prefix("LowCardinality(")
            .unwrap_or(&self.type_name);
        if inner.starts_with("Nullable(") {
            return nullable_key;
        }
        const NOT_SORTABLE: [&str; 10] = [
            "Array(",
            "Map(",
            "Tuple(",
            "Nested(",
            "JSON",
            "Object(",
            "Variant(",
            "Dynamic",
            "AggregateFunction(",
            "SimpleAggregateFunction(",
        ];
        !NOT_SORTABLE.iter().any(|p| inner.starts_with(p))
    }
}

/// A projection of the table, as `system.projections` describes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Projection {
    pub name: String,
    /// The SELECT between the parentheses of `PROJECTION name (...)`.
    pub query: String,
}

#[derive(Debug, Deserialize)]
struct TableRow {
    engine: String,
    engine_full: String,
    partition_key: String,
    sorting_key: String,
    primary_key: String,
    sampling_key: String,
    skip_indexes: u64,
}

#[derive(Debug, Deserialize)]
struct ProjectionRow {
    name: String,
    query: String,
    /// `WITH SETTINGS (...)` of the projection. Builds that have no such clause have no
    /// such column either.
    #[serde(default)]
    settings: BTreeMap<String, String>,
}

/// One line of what clickhouse-local says about the scratch table.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Described {
    Table(TableRow),
    Column(Column),
    Projection(ProjectionRow),
}

/// Parts of the definition that the trial tables leave out and that matter to the copy the
/// report says to build: `CREATE TABLE ... AS` with an ENGINE clause takes the columns, the
/// skip indexes, the projections, PRIMARY KEY and SAMPLE BY over from the table, and leaves
/// its TTL and its settings behind.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Clauses {
    /// The table was created with a PRIMARY KEY clause.
    #[serde(default, skip_serializing_if = "is_false")]
    pub primary_key: bool,
    /// The expression of SAMPLE BY, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sample_by: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ttl: bool,
    /// Names of the table settings that are not carried over to the trial tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<String>,
    /// The engine as the statement names it, when it is a Replicated one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub replicated: String,
    /// Names of the projections that keep `_part_offset`: the trial tables leave them
    /// out, and the copy has them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pointer_projections: Vec<String>,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

impl Clauses {
    fn is_empty(&self) -> bool {
        *self == Clauses::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Table {
    pub database: String,
    pub name: String,
    /// Engine as clickhouse-local creates it, e.g. `ReplacingMergeTree` for a
    /// `SharedReplacingMergeTree` table.
    pub engine: String,
    pub engine_args: Vec<String>,
    pub partition_key: String,
    /// The ORDER BY the table has today, one entry per expression.
    pub sorting_key: Vec<String>,
    /// Table settings carried over to the trial tables, as `name = value`.
    pub settings: Vec<String>,
    pub columns: Vec<Column>,
    /// See [`Clauses`].
    #[serde(default, skip_serializing_if = "Clauses::is_empty")]
    pub clauses: Clauses,
    /// The projections of the table that every trial table has too: all but the ones that
    /// keep `_part_offset`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projections: Vec<Projection>,
    /// What the trial tables take over from the definition besides the columns, and the
    /// parts of it they do not reproduce.
    pub notes: Vec<String>,
}

/// The sorting key as the statement has it. For VersionedCollapsingMergeTree, ClickHouse
/// puts the version column at the end of the sorting key by itself, and `system.tables`
/// shows it there. It is not a column of the ORDER BY the table was written with, and a
/// trial table gets it again from its engine.
fn written_key(
    engine: &str,
    engine_args: &[String],
    mut sorting_key: Vec<String>,
    primary_key: &[String],
) -> Vec<String> {
    let version = engine_args.get(1);
    if engine == "VersionedCollapsingMergeTree"
        && sorting_key.last() == version
        && sorting_key.len() == primary_key.len() + 1
        && sorting_key.starts_with(primary_key)
    {
        sorting_key.pop();
    }
    sorting_key
}

/// A whole number as a table setting can have it: `8192`, `1000.` (how ClickHouse prints
/// `1e3`), or with a size suffix, where `2k` is 2,000 and `1Mi` is 1,048,576.
fn setting_number(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let factor: u64 = match text[digits.len()..].to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1_000,
        "m" => 1_000_000,
        "g" => 1_000_000_000,
        "t" => 1_000_000_000_000,
        "ki" => 1 << 10,
        "mi" => 1 << 20,
        "gi" => 1 << 30,
        "ti" => 1 << 40,
        _ => return None,
    };
    let number: f64 = digits.parse().ok()?;
    (number >= 0.0 && number.fract() == 0.0 && number < 1e15)
        .then(|| (number as u64).saturating_mul(factor))
}

/// Whether the ORDER BY in `engine_full` sorts one of its expressions in descending order.
/// ClickHouse prints such a key as `tuple(tenant, ts DESC)`, or as `ts DESC` when it is one
/// expression. A column called `desc` stands where an operand does.
fn sorts_descending(engine_full: &str) -> bool {
    let Some(at) = sql::find_keyword_pair(engine_full, "ORDER", "BY") else {
        return false;
    };
    // From `BY` on, so that a key column called `ttl` is read as the column it is.
    let from_by = &engine_full[at + "ORDER".len()..].trim_start();
    let end = ["TTL", "SETTINGS"]
        .iter()
        .filter_map(|clause| sql::find_table_clause(from_by, clause))
        .chain(sql::find_keyword_pair(from_by, "SAMPLE", "BY"))
        .min()
        .unwrap_or(from_by.len());
    let mut key = from_by["BY".len()..end].trim();
    let in_tuple = key
        .get(.."tuple".len())
        .is_some_and(|word| word.eq_ignore_ascii_case("tuple"));
    if in_tuple && key["tuple".len()..].trim_start().starts_with('(') {
        key = key["tuple".len()..].trim_start();
    }
    sql::parse_key_list(key).iter().any(|expr| {
        let Some((head, last)) = expr.trim_end().rsplit_once(char::is_whitespace) else {
            return false;
        };
        last.eq_ignore_ascii_case("DESC")
            && head.trim_end().ends_with(|c: char| {
                c.is_alphanumeric() || matches!(c, '_' | ')' | ']' | '`' | '"')
            })
    })
}

const ON_CLUSTER: &str = "ON CLUSTER";
const STORAGE: &str = "the storage policy";
const TABLE_TTL: &str = "TTL";

/// The statement without the part clickhouse-local refused it for, and the name of that
/// part. None when the error is about something else, or the part is not found.
fn without_server_part(statement: &str, error: &str) -> Option<(String, &'static str)> {
    // `ON CLUSTER '{cluster}'` fails on the macro before the cluster is looked up.
    if error.contains("CLUSTER_DOESNT_EXIST")
        || error.contains("Requested cluster")
        || error.contains("No macro")
    {
        return Some((sql::without_on_cluster(statement)?, ON_CLUSTER));
    }
    if error.contains("UNKNOWN_POLICY") || error.contains("UNKNOWN_DISK") {
        let rewritten = sql::without_settings(statement, &["storage_policy", "disk"])?;
        return Some((rewritten, STORAGE));
    }
    // A TTL that moves parts TO DISK or TO VOLUME. The trial tables have no TTL anyway.
    if error.contains("BAD_TTL_EXPRESSION") {
        return Some((sql::without_table_ttl(statement)?, TABLE_TTL));
    }
    None
}

/// Table settings the trial tables keep, because they change what a query reads: how the
/// sorting key and its granules behave, and whether a merge keeps the projections of a
/// table that drops or combines rows. They are read back from the scratch table, so the
/// build at hand knows each of them.
const CARRIED_SETTINGS: [&str; 4] = [
    "index_granularity",
    "index_granularity_bytes",
    "allow_nullable_key",
    "deduplicate_merge_projection_mode",
];

/// `projection p`, `projections p and q`, or `12 projections` when the names are many.
fn named_projections(names: &[&str]) -> String {
    match names {
        [name] => format!("projection {}", name),
        [first, second] => format!("projections {} and {}", first, second),
        [first, second, third] => format!("projections {}, {} and {}", first, second, third),
        _ => format!("{} projections", names.len()),
    }
}

/// The default of `index_granularity_bytes`: a granule ends at this many bytes of rows
/// when that comes before `index_granularity` rows.
const GRANULE_BYTES: u64 = 10 * 1024 * 1024;

impl Table {
    /// Reads the CREATE TABLE statement from `schema_file`, creates the table in a scratch
    /// database under `work` and asks clickhouse-local what it is made of.
    pub fn load(
        local: &Local,
        work: &Path,
        schema_file: &Path,
        wanted: Option<&str>,
    ) -> Result<Table> {
        let text = std::fs::read_to_string(schema_file)
            .with_context(|| format!("could not read {}", schema_file.display()))?;
        // Some editors put a byte order mark in front of the text.
        let text = text.trim_start_matches('\u{feff}');
        // `clickhouse client -q "SHOW CREATE TABLE t" > schema.sql` writes the statement on
        // one line, with `\n` for each line break and `\'` for each quote.
        let unescaped = !text.trim_end().contains('\n') && sql::is_escaped_output(text);
        let text = if unescaped {
            sql::unescape_tsv(text)
        } else {
            text.to_string()
        };
        let text = text.as_str();
        let mut found: Vec<(Option<String>, String, String)> = sql::split_statements(text)
            .into_iter()
            .filter_map(|stmt| sql::parse_table_name(&stmt).map(|(db, name)| (db, name, stmt)))
            .collect();
        if found.is_empty() {
            bail!("no CREATE TABLE statement in {}", schema_file.display());
        }
        let (database, name, statement) = match wanted {
            Some(w) => {
                // `events`, `db.events`, or either part in backticks, as `chordin pull` takes
                // it. A name that does not read as one is compared as it is.
                let (wanted_db, wanted_name) =
                    sql::parse_table_ref(w).unwrap_or((None, w.to_string()));
                let position = found
                    .iter()
                    .position(|(db, name, _)| {
                        let db = db.as_deref().unwrap_or("default");
                        (*name == wanted_name
                            && wanted_db.as_deref().is_none_or(|wanted| wanted == db))
                            || name == w
                            || format!("{}.{}", db, name) == w
                    })
                    .ok_or_else(|| {
                        anyhow!("{} has no CREATE TABLE for {}", schema_file.display(), w)
                    })?;
                found.swap_remove(position)
            }
            None if found.len() == 1 => found.swap_remove(0),
            None => {
                let names: Vec<String> = found
                    .iter()
                    .map(|(db, name, _)| format!("{}.{}", db.as_deref().unwrap_or("default"), name))
                    .collect();
                bail!(
                    "{} has several CREATE TABLE statements ({}); pick one with --table",
                    schema_file.display(),
                    names.join(", ")
                );
            }
        };
        let database = database.unwrap_or_else(|| "default".to_string());

        let scratch = work.join("schema");
        // A statement taken from a server can name things only that server has: a cluster,
        // a storage policy, a disk or a volume. None of them changes what a query reads, so
        // when clickhouse-local refuses the statement for one of them, that part is taken
        // out and the statement tried again.
        let written = statement.clone();
        let mut statement = statement;
        let mut left_out: Vec<&str> = Vec::new();
        loop {
            let create = format!(
                "CREATE DATABASE IF NOT EXISTS {};\n{}\n;\n",
                sql::quote_ident(&database),
                sql::rewrite_engine(&statement)?
            );
            let error = match local.run(&scratch, &create, Mode::Strict) {
                Ok(_) => break,
                Err(error) => error,
            };
            match without_server_part(&statement, &format!("{:#}", error)) {
                Some((rewritten, part)) => {
                    statement = rewritten;
                    left_out.push(part);
                }
                None => {
                    return Err(error)
                        .context("the CREATE TABLE statement does not run on clickhouse-local")
                }
            }
        }

        // The projections are read with `*`: the column that holds their own settings is
        // not in every build.
        let describe = format!(
            "SELECT 'table' AS kind, engine, engine_full, partition_key, sorting_key, primary_key, sampling_key, \
             (SELECT count() FROM system.data_skipping_indices WHERE database = {db} AND table = {table}) AS skip_indexes \
             FROM system.tables WHERE database = {db} AND name = {table} \
             FORMAT JSONEachRow SETTINGS output_format_json_quote_64bit_integers = 0;\n\
             SELECT 'column' AS kind, name, type, default_kind, default_expression, compression_codec \
             FROM system.columns WHERE database = {db} AND table = {table} \
             ORDER BY position FORMAT JSONEachRow;\n\
             SELECT 'projection' AS kind, * \
             FROM system.projections WHERE database = {db} AND table = {table} \
             FORMAT JSONEachRow SETTINGS output_format_json_quote_64bit_integers = 0;\n",
            db = sql::quote_str(&database),
            table = sql::quote_str(&name)
        );
        let out = local.run(&scratch, &describe, Mode::Strict)?;
        let mut row: Option<TableRow> = None;
        let mut columns: Vec<Column> = Vec::new();
        let mut projection_rows: Vec<ProjectionRow> = Vec::new();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str(line).context("unexpected output of the system tables")? {
                Described::Table(found) => row = Some(found),
                Described::Column(column) => columns.push(column),
                Described::Projection(projection) => projection_rows.push(projection),
            }
        }
        let row = row.ok_or_else(|| anyhow!("table {}.{} was not created", database, name))?;

        let engine_clause = sql::find_engine(&format!("ENGINE = {}", row.engine_full));
        let engine_args = engine_clause.map(|c| c.args).unwrap_or_default();

        let mut settings = Vec::new();
        let mut clauses = Clauses::default();
        if let Some(at) = sql::find_table_clause(&row.engine_full, "SETTINGS") {
            for item in sql::split_top_level(&row.engine_full[at + "SETTINGS".len()..], b',') {
                let setting = item.split('=').next().unwrap_or("").trim();
                if CARRIED_SETTINGS.contains(&setting) {
                    settings.push(item);
                } else if !setting.is_empty() {
                    clauses.settings.push(setting.to_string());
                }
            }
        }
        // Settings that were taken out of the statement are settings the copy lacks too.
        for name in ["storage_policy", "disk"] {
            if left_out.contains(&STORAGE) && sql::without_settings(&written, &[name]).is_some() {
                clauses.settings.push(name.to_string());
            }
        }
        clauses.primary_key = sql::find_keyword(&row.engine_full, "PRIMARY KEY").is_some();
        clauses.sample_by = row.sampling_key.clone();
        clauses.ttl = sql::find_table_clause(&row.engine_full, "TTL").is_some()
            || left_out.contains(&TABLE_TTL);
        if let Some(written) = sql::find_engine(&statement) {
            if written.name.starts_with("Replicated") {
                clauses.replicated = written.name;
            }
        }

        let sorting_key = written_key(
            &row.engine,
            &engine_args,
            sql::parse_key_list(&row.sorting_key),
            &sql::parse_key_list(&row.primary_key),
        );
        let mut notes = Vec::new();
        if sorts_descending(&row.engine_full) {
            notes.push(
                "the ORDER BY of the table sorts a column in descending order (DESC); the trial tables sort every key column in ascending order, the one for today's ordering too, so a query that reads the rows in that order is measured on another table"
                    .to_string(),
            );
        }
        if unescaped {
            notes.push(
                "the schema file has its line breaks written out as \\n, as SHOW CREATE TABLE prints them without FORMAT TSVRaw; it was read with the line breaks put back"
                    .to_string(),
            );
        }
        if left_out.contains(&ON_CLUSTER) {
            notes.push(
                "ON CLUSTER is left out of the statement: the trial tables are on this machine"
                    .to_string(),
            );
        }
        if left_out.contains(&STORAGE) {
            notes.push(
                "the storage policy of the table is left out: clickhouse-local does not have the disks of the server, and where a part is stored does not change what a query reads"
                    .to_string(),
            );
        }
        if sql::parse_key_list(&row.primary_key) != sorting_key {
            notes.push(format!(
                "PRIMARY KEY ({}) differs from ORDER BY; trial tables use the whole ORDER BY as primary key",
                row.primary_key
            ));
        }
        if !row.sampling_key.is_empty() {
            notes.push(format!(
                "SAMPLE BY {} is not carried over to the trial tables",
                row.sampling_key
            ));
        }
        if clauses.ttl {
            notes.push("TTL is not carried over to the trial tables".to_string());
        }
        if row.skip_indexes > 0 {
            notes.push(format!(
                "{} skip index(es) not carried over to the trial tables; queries they serve read more here than on the real table",
                row.skip_indexes
            ));
        }
        // A projection that keeps `_part_offset` points back into the rows of the table,
        // and ClickHouse uses it the way it uses a skip index: to pick the granules of the
        // table to read. It stays out of the trial tables for the same reason.
        let (pointers, projection_rows): (Vec<ProjectionRow>, Vec<ProjectionRow>) = projection_rows
            .into_iter()
            .partition(|p| sql::mentions(&p.query, "_part_offset"));
        clauses.pointer_projections = pointers.iter().map(|p| p.name.clone()).collect();
        if !pointers.is_empty() {
            let names: Vec<&str> = pointers.iter().map(|p| p.name.as_str()).collect();
            let one = pointers.len() == 1;
            notes.push(format!(
                "{} not carried over to the trial tables: {} _part_offset and {} like a skip index, as a pointer into the table's rows; queries {} read more here than on the real table",
                named_projections(&names),
                if one { "it keeps" } else { "they keep" },
                if one { "works" } else { "work" },
                if one { "it serves" } else { "they serve" },
            ));
        }
        if !projection_rows.is_empty() {
            let names: Vec<&str> = projection_rows.iter().map(|p| p.name.as_str()).collect();
            notes.push(format!(
                "every trial table is built with the table's {}, as the real table is",
                named_projections(&names)
            ));
        }
        for projection in &projection_rows {
            if !projection.settings.is_empty() {
                let own: Vec<String> = projection
                    .settings
                    .iter()
                    .map(|(name, value)| format!("{} = {}", name, value))
                    .collect();
                notes.push(format!(
                    "projection {} has settings of its own ({}); the trial tables build it with the settings of the table",
                    projection.name,
                    own.join(", ")
                ));
            }
        }
        let projections = projection_rows
            .into_iter()
            .map(|p| Projection {
                name: p.name,
                query: p.query,
            })
            .collect();

        Ok(Table {
            database,
            name,
            engine: row.engine,
            engine_args,
            partition_key: row.partition_key,
            sorting_key,
            settings,
            columns,
            clauses,
            projections,
            notes,
        })
    }

    pub fn qualified(&self) -> String {
        format!(
            "{}.{}",
            sql::quote_ident(&self.database),
            sql::quote_ident(&self.name)
        )
    }

    /// The names of the projections the table has, those the trial tables leave out
    /// among them.
    pub fn projection_names(&self) -> Vec<&str> {
        self.projections
            .iter()
            .map(|p| p.name.as_str())
            .chain(self.clauses.pointer_projections.iter().map(String::as_str))
            .collect()
    }

    /// For every engine but plain MergeTree the sorting key also decides which rows count as
    /// the same row (ReplacingMergeTree, SummingMergeTree, ...). Adding or removing a key
    /// column would change the data itself, so only the order of the existing columns is free.
    pub fn fixed_key_set(&self) -> bool {
        self.engine != "MergeTree"
    }

    fn setting(&self, wanted: &str) -> Option<u64> {
        self.settings.iter().find_map(|s| {
            let (name, value) = s.split_once('=')?;
            if name.trim() != wanted {
                return None;
            }
            // A switch can be written as a number or as a word.
            match value.trim().trim_matches('\'') {
                v if v.eq_ignore_ascii_case("true") => Some(1),
                v if v.eq_ignore_ascii_case("false") => Some(0),
                v => setting_number(v),
            }
        })
    }

    /// Whether the table lets a Nullable column into its sorting key.
    pub fn allows_nullable_key(&self) -> bool {
        self.setting("allow_nullable_key") == Some(1)
    }

    /// Rows per granule in the table as it is defined.
    pub fn index_granularity(&self) -> u64 {
        self.setting("index_granularity").unwrap_or(8192)
    }

    /// Bytes per granule in the table as it is defined; 0 when granules are a fixed
    /// number of rows.
    pub fn index_granularity_bytes(&self) -> u64 {
        self.setting("index_granularity_bytes")
            .unwrap_or(GRANULE_BYTES)
    }

    /// The CREATE TABLE statement of a trial table: the definition with another ORDER BY.
    /// The projections are written out again from what `system.projections` says about
    /// them. `granule_rows` replaces the table's `index_granularity` when the trial table
    /// holds a sample (see [`scaled_granularity`]); the byte limit of a granule shrinks
    /// with it.
    pub fn create_sql(&self, key: &[String], granule_rows: Option<u64>) -> String {
        let mut columns: Vec<String> = self
            .columns
            .iter()
            .map(|c| {
                let mut line = format!("    {} {}", sql::quote_ident(&c.name), c.type_name);
                if !c.default_kind.is_empty() {
                    line.push(' ');
                    line.push_str(&c.default_kind);
                    if !c.default_expression.is_empty() {
                        line.push(' ');
                        line.push_str(&c.default_expression);
                    }
                }
                if !c.compression_codec.is_empty() {
                    line.push(' ');
                    line.push_str(&c.compression_codec);
                }
                line
            })
            .collect();
        columns.extend(self.projections.iter().map(|projection| {
            format!(
                "    PROJECTION {} ({})",
                sql::quote_ident(&projection.name),
                projection.query
            )
        }));
        let mut ddl = format!(
            "CREATE TABLE {} (\n{}\n) ENGINE = {}",
            self.qualified(),
            columns.join(",\n"),
            sql::render_engine(&self.engine, &self.engine_args)
        );
        if !self.partition_key.is_empty() {
            ddl.push_str(&format!(" PARTITION BY {}", self.partition_key));
        }
        ddl.push_str(&format!(" ORDER BY {}", render_key(key)));
        let mut settings: Vec<String> = self.settings.clone();
        if let Some(rows) = granule_rows {
            let (base_rows, base_bytes) =
                (self.index_granularity(), self.index_granularity_bytes());
            settings.retain(|s| {
                let name = s.split('=').next().map(str::trim);
                name != Some("index_granularity") && name != Some("index_granularity_bytes")
            });
            settings.push(format!("index_granularity = {}", rows));
            if base_bytes > 0 && base_rows > 0 {
                let bytes = (base_bytes as f64 * rows as f64 / base_rows as f64).round() as u64;
                settings.push(format!("index_granularity_bytes = {}", bytes.max(1)));
            } else if base_bytes == 0 {
                settings.push("index_granularity_bytes = 0".to_string());
            }
        }
        // When a trial table does need a merge, the merge reads all columns in one pass.
        // The column-by-column merge is several times slower on granules this small, and
        // this way the merged part has its granules where a single sorted block has them.
        settings.push("enable_vertical_merge_algorithm = 0".to_string());
        ddl.push_str(&format!(" SETTINGS {}", settings.join(", ")));
        ddl
    }
}

/// Rows per granule for a trial table that holds `sample_rows` of a table with `table_rows`.
///
/// A granule is a fixed number of rows. With a seventh of the rows and the same granule
/// size, one granule covers seven times as much of the data, and a key prunes far less on
/// the sample than it does on the real table. Shrinking the granule by the sampling ratio
/// keeps the share of the data per granule the same.
pub fn scaled_granularity(base: u64, sample_rows: u64, table_rows: u64) -> u64 {
    if sample_rows == 0 || table_rows <= sample_rows {
        return base;
    }
    let scaled = (base as f64 * sample_rows as f64 / table_rows as f64).round() as u64;
    scaled.max(1)
}

/// `(a, b)` for a key, `tuple()` for no key.
pub fn render_key(key: &[String]) -> String {
    if key.is_empty() {
        "tuple()".to_string()
    } else {
        format!("({})", key.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_name: &str, default_kind: &str) -> Column {
        Column {
            name: name.to_string(),
            type_name: type_name.to_string(),
            default_kind: default_kind.to_string(),
            default_expression: if default_kind.is_empty() {
                String::new()
            } else {
                "a % 7".to_string()
            },
            compression_codec: String::new(),
        }
    }

    #[test]
    fn key_eligibility() {
        let key = |columns: &[&str]| columns.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        let args = key(&["sign", "ver"]);
        // The version column ClickHouse added at the end is not part of the written key...
        assert_eq!(
            written_key(
                "VersionedCollapsingMergeTree",
                &args,
                key(&["tenant", "ts", "ver"]),
                &key(&["tenant", "ts"])
            ),
            ["tenant", "ts"]
        );
        // ...and one the statement has in its ORDER BY is.
        assert_eq!(
            written_key(
                "VersionedCollapsingMergeTree",
                &args,
                key(&["tenant", "ver", "ts"]),
                &key(&["tenant", "ver", "ts"])
            ),
            ["tenant", "ver", "ts"]
        );
        assert_eq!(
            written_key(
                "ReplacingMergeTree",
                &key(&["x", "ver"]),
                key(&["tenant", "ver"]),
                &key(&["tenant"])
            ),
            ["tenant", "ver"]
        );
        assert!(column("a", "UInt32", "").can_be_key(false));
        assert!(column("a", "LowCardinality(String)", "").can_be_key(false));
        assert!(column("a", "UInt8", "MATERIALIZED").can_be_key(false));
        assert!(!column("a", "Nullable(String)", "").can_be_key(false));
        assert!(!column("a", "LowCardinality(Nullable(String))", "").can_be_key(false));
        assert!(!column("a", "Array(String)", "").can_be_key(false));
        assert!(!column("a", "UInt32", "ALIAS").can_be_key(false));
        // With allow_nullable_key = 1 on the table.
        assert!(column("a", "Nullable(String)", "").can_be_key(true));
        assert!(column("a", "LowCardinality(Nullable(String))", "").can_be_key(true));
        assert!(!column("a", "Array(String)", "").can_be_key(true));
        assert!(!column("a", "Nullable(String)", "ALIAS").can_be_key(true));
    }

    #[test]
    fn rebuilds_the_definition_with_another_key() {
        let table = Table {
            database: "d".to_string(),
            name: "t".to_string(),
            engine: "ReplacingMergeTree".to_string(),
            engine_args: vec!["v".to_string()],
            partition_key: "toYear(c)".to_string(),
            sorting_key: vec!["a".to_string()],
            settings: vec!["index_granularity = 4096".to_string()],
            columns: vec![
                column("a", "UInt32", ""),
                column("m", "UInt8", "MATERIALIZED"),
            ],
            clauses: Clauses::default(),
            projections: Vec::new(),
            notes: Vec::new(),
        };
        assert_eq!(
            table.create_sql(&["c".to_string(), "a".to_string()], None),
            "CREATE TABLE `d`.`t` (\n    `a` UInt32,\n    `m` UInt8 MATERIALIZED a % 7\n) ENGINE = ReplacingMergeTree(v) PARTITION BY toYear(c) ORDER BY (c, a) SETTINGS index_granularity = 4096, enable_vertical_merge_algorithm = 0"
        );
        assert!(table.create_sql(&[], None).contains("ORDER BY tuple()"));
        assert_eq!(table.index_granularity(), 4096);
        // A seventh of the rows per granule, and a seventh of the bytes.
        assert!(table.create_sql(&["a".to_string()], Some(585)).ends_with(
            "ORDER BY (a) SETTINGS index_granularity = 585, index_granularity_bytes = 1497600, enable_vertical_merge_algorithm = 0"
        ));
        let mut fixed = table.clone();
        fixed
            .settings
            .push("index_granularity_bytes = 0".to_string());
        assert!(fixed.create_sql(&["a".to_string()], Some(585)).ends_with(
            "SETTINGS index_granularity = 585, index_granularity_bytes = 0, enable_vertical_merge_algorithm = 0"
        ));
        assert!(table.fixed_key_set());
    }

    #[test]
    fn tells_a_descending_key_from_a_column_called_desc() {
        assert!(sorts_descending(
            "MergeTree ORDER BY (tenant, ts DESC) SETTINGS a = 1"
        ));
        assert!(sorts_descending(
            "MergeTree PRIMARY KEY tenant ORDER BY (tenant, toDate(ts) DESC)"
        ));
        assert!(sorts_descending("MergeTree ORDER BY (desc DESC, id)"));
        // The way engine_full has it.
        assert!(sorts_descending(
            "MergeTree ORDER BY tuple(tenant, ts DESC) SETTINGS allow_experimental_reverse_key = 1, index_granularity = 8192"
        ));
        assert!(sorts_descending(
            "MergeTree PRIMARY KEY tenant ORDER BY tuple(toDate(ts) DESC, tenant) TTL ts + toIntervalDay(1)"
        ));
        assert!(sorts_descending(
            "MergeTree ORDER BY ts DESC SETTINGS index_granularity = 8192"
        ));
        assert!(!sorts_descending(
            "MergeTree ORDER BY tuple(tenant, desc) SETTINGS index_granularity = 8192"
        ));
        assert!(!sorts_descending("MergeTree ORDER BY tuple()"));
        assert!(!sorts_descending(
            "MergeTree ORDER BY (category, desc) SETTINGS a = 1"
        ));
        assert!(!sorts_descending(
            "MergeTree ORDER BY desc TTL d + toIntervalDay(1)"
        ));
        assert!(!sorts_descending("MergeTree ORDER BY (a, b) SAMPLE BY b"));
        assert!(!sorts_descending("Log"));
    }

    #[test]
    fn reads_a_switch_written_as_a_word() {
        let table = |settings: &str| Table {
            database: "d".to_string(),
            name: "t".to_string(),
            engine: "MergeTree".to_string(),
            engine_args: Vec::new(),
            partition_key: String::new(),
            sorting_key: Vec::new(),
            settings: sql::split_top_level(settings, b','),
            columns: Vec::new(),
            clauses: Default::default(),
            projections: Vec::new(),
            notes: Vec::new(),
        };
        assert!(table("index_granularity = 1024, allow_nullable_key = true").allows_nullable_key());
        assert!(table("allow_nullable_key = 1").allows_nullable_key());
        assert!(!table("allow_nullable_key = false").allows_nullable_key());
        assert!(!table("index_granularity = 1024").allows_nullable_key());
        assert_eq!(table("index_granularity = 1024").index_granularity(), 1024);
        // The ways ClickHouse takes and prints a number.
        assert_eq!(table("index_granularity = '2k'").index_granularity(), 2000);
        assert_eq!(table("index_granularity = 1000.").index_granularity(), 1000);
        assert_eq!(
            table("index_granularity_bytes = '1Mi'").index_granularity_bytes(),
            1 << 20
        );
        assert_eq!(setting_number("0"), Some(0));
        assert_eq!(setting_number("2.5"), None);
        assert_eq!(setting_number("many"), None);
    }

    #[test]
    fn keeps_the_projections() {
        let table = Table {
            database: "d".to_string(),
            name: "t".to_string(),
            engine: "MergeTree".to_string(),
            engine_args: Vec::new(),
            partition_key: String::new(),
            sorting_key: vec!["a".to_string()],
            settings: Vec::new(),
            columns: vec![column("a", "UInt32", ""), column("b", "String", "")],
            clauses: Clauses::default(),
            projections: vec![
                Projection {
                    name: "by_b".to_string(),
                    query: "SELECT * ORDER BY b".to_string(),
                },
                Projection {
                    name: "per-b".to_string(),
                    query: "SELECT b, count() GROUP BY b".to_string(),
                },
            ],
            notes: Vec::new(),
        };
        assert_eq!(
            table.create_sql(&["b".to_string()], None),
            "CREATE TABLE `d`.`t` (\n    `a` UInt32,\n    `b` String,\n    PROJECTION `by_b` (SELECT * ORDER BY b),\n    PROJECTION `per-b` (SELECT b, count() GROUP BY b)\n) ENGINE = MergeTree ORDER BY (b) SETTINGS enable_vertical_merge_algorithm = 0"
        );
        // A record written before the trial tables had them reads as a table with none.
        let old = r#"{"database":"d","name":"t","engine":"MergeTree","engine_args":[],"partition_key":"","sorting_key":["a"],"settings":[],"columns":[],"notes":[]}"#;
        let read: Table = serde_json::from_str(old).unwrap();
        assert!(read.projections.is_empty());
    }

    #[test]
    fn names_the_projections_the_trial_tables_keep() {
        assert_eq!(named_projections(&["p"]), "projection p");
        assert_eq!(named_projections(&["p", "q"]), "projections p and q");
        assert_eq!(
            named_projections(&["p", "q", "r"]),
            "projections p, q and r"
        );
        assert_eq!(named_projections(&["p", "q", "r", "s"]), "4 projections");
    }

    #[test]
    fn granules_shrink_with_the_sample() {
        // UK price paid: 4,544,811 of 31,791,593 rows.
        assert_eq!(scaled_granularity(8192, 4_544_811, 31_791_593), 1171);
        // Not a sample, or no row count given for the table: unchanged.
        assert_eq!(scaled_granularity(8192, 1000, 1000), 8192);
        assert_eq!(scaled_granularity(8192, 1000, 10), 8192);
        assert_eq!(scaled_granularity(8192, 1, 1_000_000_000), 1);
    }
}
