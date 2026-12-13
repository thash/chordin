//! One trial: build the table with a candidate ORDER BY, load the sample, run the workload
//! and read back what each query cost.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::local::{Local, Mode};
use crate::report::{projection_names, projection_sql};
use crate::schema::{render_key, scaled_granularity, Table};
use crate::sql::{self, last_name, quote_ident, quote_str};
use crate::workload::{first_line, Query};

/// How a trial is measured, in words, for the record.
pub const METHOD: [&str; 8] = [
    "every ordering gets its own table: a single-threaded INSERT that keeps the row order of the data file and sorts as many rows in one block as memory allows, then OPTIMIZE TABLE ... FINAL when that left several parts in a partition or the engine merges rows by their key; the same inputs build the same table byte for byte",
    "the queries run unmodified with max_threads = 1 and use_query_condition_cache = 0, which makes the rows read the same on every run",
    "clickhouse-local runs in the time zone UTC, whatever the zone of the machine: a time written without a zone, in a query or in the data file, is read as UTC",
    "read_rows, read_bytes and marks (ProfileEvents['SelectedMarks']) come from system.query_log",
    "when the data file is a sample, EXPLAIN ESTIMATE says for each query with a LIMIT of its own and no JOIN how many rows its index selects; a query that read clearly fewer stopped at its LIMIT, and a note names it",
    "every trial table has the projections of the table (table.projections); a query ClickHouse reads from a projection counts the rows it reads there, and trials[].read_from_projections names the projection",
    "a query that fails under an ordering is charged the whole table for that ordering",
    "projection_trial, when present: the table under the best ordering built once more, the same way, with the projections of summary.projection_candidates defined before the INSERT; what the queries read with a projection is measured on it",
];

#[derive(Debug, Clone, Serialize)]
pub struct QueryMetric {
    pub read_rows: u64,
    pub read_bytes: u64,
    /// Granules selected by the primary index.
    pub marks: u64,
    /// Rows in those granules, as `EXPLAIN ESTIMATE` counts them. Asked for when the data
    /// file is a sample and the query can stop at a LIMIT (`stops_at_a_limit`). Not in the
    /// record.
    #[serde(skip)]
    pub selected_rows: Option<u64>,
    /// Fastest of the runs. Noisy on a laptop; the ranking does not use it.
    pub duration_ms: u64,
    pub error: Option<String>,
    /// The projections ClickHouse read the query from, by name. Empty when it read the
    /// table itself.
    pub projections: Vec<String>,
}

impl QueryMetric {
    /// The rows this query is charged with: what it read, or the whole table when it failed
    /// under this ordering (a query with `force_primary_key`, for example, fails under any
    /// key that does not serve it).
    pub fn charged_rows(&self, total_rows: u64) -> u64 {
        if self.error.is_some() {
            total_rows
        } else {
            self.read_rows
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Trial {
    pub key: Vec<String>,
    /// One entry per workload query, in workload order.
    pub queries: Vec<QueryMetric>,
    pub rows: u64,
    pub bytes_on_disk: u64,
    pub parts: u64,
    pub seconds: f64,
}

#[derive(Deserialize)]
struct LogRow {
    /// The text of a SET statement, empty for any other statement.
    set: String,
    ok: u8,
    read_rows: u64,
    read_bytes: u64,
    marks: u64,
    duration_ms: u64,
    exception: String,
    projections: Vec<String>,
}

#[derive(Deserialize)]
struct PartsRow {
    rows: u64,
    bytes_on_disk: u64,
    parts: u64,
}

#[derive(Deserialize)]
struct FileColumn {
    name: String,
}

#[derive(Deserialize)]
struct MemoryRow {
    memory_limit: String,
}

/// Bytes of rows (uncompressed) the INSERT sorts and writes as one part: an eighth of the
/// memory clickhouse-local allows itself, which is 90% of the machine's by default.
///
/// A sample that fits in one block becomes one sorted part per partition and needs no
/// merge afterwards. On a table of a hundred columns the merge is most of the build.
fn insert_block_bytes(memory_limit: u64) -> u64 {
    (memory_limit / 8).clamp(256 << 20, 16 << 30)
}

/// The block size when clickhouse-local does not say how much memory it may use.
const INSERT_BLOCK_BYTES: u64 = 1 << 30;

/// Reads a `SET log_comment = 'chordin:N'` statement of the workload script: `Some(Some(N))`
/// for the SET in front of query N, `Some(None)` for the one after the last query, `None`
/// for any other SET.
fn label_set(statement: &str) -> Option<Option<usize>> {
    let value = statement
        .trim()
        .strip_prefix("SET log_comment = '")?
        .trim_end_matches(';')
        .strip_suffix('\'')?;
    if value.is_empty() {
        return Some(None);
    }
    Some(value.strip_prefix("chordin:")?.parse().ok())
}

/// Whether reading fewer rows than the index selected can be put down to a LIMIT. The
/// query has one of its own (`LIMIT`, or `SELECT TOP n`): under a LIMIT inside a subquery
/// the rows the outer query reads hide what the subquery saved. And it has no JOIN: a join
/// can filter one side by the keys of the other while it runs, which the estimate does not
/// know of, and what that saves it saves on the whole table too.
fn stops_at_a_limit(sql: &str) -> bool {
    (sql::has_word_outside_brackets(sql, "LIMIT") || sql::has_word_outside_brackets(sql, "TOP"))
        && !sql::mentions(&sql.to_ascii_uppercase(), "JOIN")
}

/// Says which columns of the table the data file does not have. The INSERT fills such a
/// column with its default in every row, and a filter on it then reads nothing or everything.
fn column_notes(table: &Table, in_file: &[String]) -> Vec<String> {
    // A DEFAULT computed from other columns (`day Date DEFAULT toDate(ts)`) gets its
    // values from them in the INSERT, as it does on the server.
    let computed = |c: &crate::schema::Column| {
        table
            .columns
            .iter()
            .any(|other| other.name != c.name && sql::mentions(&c.default_expression, &other.name))
    };
    let missing: Vec<&str> = table
        .columns
        .iter()
        .filter(|c| c.is_stored_input() && !in_file.contains(&c.name) && !computed(c))
        .map(|c| c.name.as_str())
        .collect();
    if missing.is_empty() {
        return Vec::new();
    }
    let unknown: Vec<&str> = in_file
        .iter()
        .filter(|name| !table.columns.iter().any(|c| &c.name == *name))
        .map(String::as_str)
        .collect();
    let one = missing.len() == 1;
    let mut note = format!(
        "the data file has no column {}: every row of the trial tables has the default value there, so a query that filters on {} is not measured",
        missing.join(", "),
        if one { "it" } else { "them" },
    );
    if !unknown.is_empty() {
        note.push_str(&format!(
            "; the file has {}, which the table does not have (column names match by their exact spelling)",
            unknown.join(", ")
        ));
    }
    vec![note]
}

pub struct Bench<'a> {
    local: &'a Local,
    table: &'a Table,
    data: PathBuf,
    insert_columns: Vec<String>,
    queries: Vec<Query>,
    runs: usize,
    work: PathBuf,
    keep: bool,
    counter: usize,
    /// Rows per granule in the trial tables, when it differs from the table's own.
    granule_rows: Option<u64>,
    /// See [`insert_block_bytes`].
    block_bytes: u64,
    /// What the data file and the table do not have in common, in words.
    data_notes: Vec<String>,
}

impl<'a> Bench<'a> {
    pub fn new(
        local: &'a Local,
        table: &'a Table,
        data: &Path,
        queries: Vec<Query>,
        runs: usize,
        work: &Path,
        keep: bool,
    ) -> Result<Bench<'a>> {
        let data = std::fs::canonicalize(data)
            .with_context(|| format!("could not find the data file {}", data.display()))?;
        // file() takes its argument as a pattern and would load the neighbours it matches.
        if data.to_string_lossy().contains(['*', '?', '{']) {
            bail!(
                "the path {} has a *, ? or {{ in it, which clickhouse-local reads as a pattern; \
                 rename the file or the directory",
                data.display()
            );
        }
        let probe = work.join("probe");
        let describe = format!(
            "DESCRIBE file({}) FORMAT JSONEachRow;\n\
             SELECT value AS memory_limit FROM system.server_settings \
             WHERE name = 'max_server_memory_usage' FORMAT JSONEachRow;\n",
            quote_str(&data.to_string_lossy())
        );
        let out = local
            .run(&probe, &describe, Mode::Strict)
            .with_context(|| format!("clickhouse-local cannot read {}", data.display()))?;
        let mut in_file = Vec::new();
        let mut block_bytes = INSERT_BLOCK_BYTES;
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            if line.contains("\"memory_limit\"") {
                if let Ok(row) = serde_json::from_str::<MemoryRow>(line) {
                    if let Ok(limit) = row.memory_limit.parse::<u64>() {
                        block_bytes = insert_block_bytes(limit);
                    }
                }
                continue;
            }
            let column: FileColumn =
                serde_json::from_str(line).context("unexpected DESCRIBE output")?;
            in_file.push(column.name);
        }
        let insert_columns: Vec<String> = table
            .columns
            .iter()
            .filter(|c| c.is_stored_input() && in_file.contains(&c.name))
            .map(|c| c.name.clone())
            .collect();
        if insert_columns.is_empty() {
            bail!(
                "{} has no column in common with {} (file columns: {})",
                data.display(),
                table.qualified(),
                in_file.join(", ")
            );
        }
        let data_notes = column_notes(table, &in_file);
        Ok(Bench {
            local,
            table,
            data,
            data_notes,
            insert_columns,
            queries,
            runs: runs.max(1),
            work: work.to_path_buf(),
            keep,
            counter: 0,
            granule_rows: None,
            block_bytes,
        })
    }

    /// Tells the bench that the data file is a sample of a table with `table_rows` rows.
    /// Trial tables then get smaller granules, by the ratio of the sample to the table.
    /// Returns the rows in the sample and the rows per granule now in use.
    pub fn sample_of(&mut self, table_rows: u64) -> Result<(u64, u64)> {
        let count = format!(
            "SELECT count() FROM file({}) FORMAT TSV;\n",
            quote_str(&self.data.to_string_lossy())
        );
        let out = self
            .local
            .run(&self.work.join("probe"), &count, Mode::Strict)?;
        let sample_rows: u64 = out
            .trim()
            .parse()
            .with_context(|| format!("unexpected row count {:?}", out.trim()))?;
        let base = self.table.index_granularity();
        let rows = scaled_granularity(base, sample_rows, table_rows);
        self.granule_rows = (rows != base).then_some(rows);
        Ok((sample_rows, rows))
    }

    pub fn queries(&self) -> &[Query] {
        &self.queries
    }

    /// Notes on columns the table and the data file do not share.
    pub fn data_notes(&self) -> &[String] {
        &self.data_notes
    }

    /// Drops the queries whose flag is false; later trials do not run them.
    pub fn retain_queries(&mut self, keep: &[bool]) {
        let mut flags = keep.iter();
        self.queries.retain(|_| *flags.next().unwrap_or(&true));
    }

    pub fn run(&mut self, key: &[String]) -> Result<Trial> {
        self.run_with_projections(key, &[])
    }

    /// A trial whose table also has a projection sorted by each of `projections`, added
    /// with the statement the report prints for it.
    pub fn run_with_projections(
        &mut self,
        key: &[String],
        projections: &[Vec<String>],
    ) -> Result<Trial> {
        let started = Instant::now();
        self.counter += 1;
        let dir = self.work.join(format!("t{:04}", self.counter));
        let result = self.measure(&dir, key, projections);
        if !self.keep {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(dir.with_extension("sql"));
        }
        let mut trial = result?;
        trial.seconds = started.elapsed().as_secs_f64();
        Ok(trial)
    }

    fn measure(&self, dir: &Path, key: &[String], projections: &[Vec<String>]) -> Result<Trial> {
        let target = self.table.qualified();
        // Defined on the empty table, so that the INSERT writes them with the rows.
        let keys: Vec<&[String]> = projections.iter().map(Vec::as_slice).collect();
        let add_projections: String = projections
            .iter()
            .zip(projection_names(&keys, &self.table.projection_names()))
            .map(|(order, name)| format!("{}\n", projection_sql(&target, &name, order)[0]))
            .collect();
        let columns = self
            .insert_columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        // The insert runs on one thread and keeps the file's row order. A parallel insert
        // splits the rows into parts differently on every run, the merged part then gets
        // its granule boundaries in slightly different places, and the rows a query reads
        // move by a granule or two. This way the same inputs build the same table,
        // byte for byte.
        //
        // The insert also sorts as many rows as fit in `block_bytes` at once, and each
        // sorted block becomes a part. A sample that fits in one block is then already
        // what OPTIMIZE ... FINAL would leave: one sorted part per partition.
        let setup = format!(
            "CREATE DATABASE IF NOT EXISTS {db};\n\
             {create};\n\
             {add_projections}\
             SET max_insert_threads = 1;\n\
             SET max_threads = 1;\n\
             SET input_format_parquet_preserve_order = 1;\n\
             SET min_insert_block_size_rows = 0;\n\
             SET min_insert_block_size_bytes = {block};\n\
             SET max_partitions_per_insert_block = 0;\n\
             INSERT INTO {target} ({columns}) SELECT {columns} FROM file({file});\n\
             SELECT max(parts) FROM (SELECT count() AS parts FROM system.parts \
             WHERE active AND database = {db_name} AND table = {table_name} \
             GROUP BY partition_id) FORMAT TSV;\n",
            db = quote_ident(&self.table.database),
            create = self.table.create_sql(key, self.granule_rows),
            add_projections = add_projections,
            block = self.block_bytes,
            target = target,
            columns = columns,
            file = quote_str(&self.data.to_string_lossy()),
            db_name = quote_str(&self.table.database),
            table_name = quote_str(&self.table.name),
        );
        let could_not_build = || {
            format!(
                "could not build the table with ORDER BY {}",
                render_key(key)
            )
        };
        let out = self
            .local
            .run(dir, &setup, Mode::Strict)
            .with_context(could_not_build)?;
        // Anything but a plain "1" or "0" gets the merge: it costs time, never correctness.
        let one_part_each = matches!(out.trim(), "0" | "1");
        // ReplacingMergeTree and its relatives only drop or combine rows in a merge.
        if !one_part_each || self.table.fixed_key_set() {
            let merge = format!("OPTIMIZE TABLE {} FINAL;\n", target);
            self.local
                .run(dir, &merge, Mode::Strict)
                .with_context(could_not_build)?;
        }

        // On a sample, a query with a LIMIT is asked how many rows its index selects: a
        // query that then reads clearly fewer stopped at its LIMIT, and its share of the
        // sample says little about its share of the table. EXPLAIN ESTIMATE reads the index,
        // and the rows of a subquery only when the index needs its result. A statement that
        // does not run this way (a query with FORMAT at its end) prints nothing, and nothing
        // is said about that query.
        let mut selected: Vec<Option<u64>> = vec![None; self.queries.len()];
        let with_limit: Vec<usize> = (0..self.queries.len())
            .filter(|i| stops_at_a_limit(&self.queries[*i].sql))
            .collect();
        if self.granule_rows.is_some() && !with_limit.is_empty() {
            let mut estimates = format!("USE {};\n", quote_ident(&self.table.database));
            for i in with_limit {
                estimates.push_str(&format!(
                    "SELECT {}, sum(rows) FROM (EXPLAIN ESTIMATE {}\n) FORMAT TSV;\n",
                    i, self.queries[i].sql
                ));
            }
            let out = self.local.run(dir, &estimates, Mode::Collect)?;
            for line in out.lines() {
                let Some((index, rows)) = line.split_once('\t') else {
                    continue;
                };
                if let (Ok(index), Ok(rows)) = (index.parse::<usize>(), rows.trim().parse()) {
                    if let Some(slot) = selected.get_mut(index) {
                        *slot = Some(rows);
                    }
                }
            }
        }

        // A `SET log_comment` goes in front of each query, and the query log is read back in
        // the order the statements ran: the rows after such a SET belong to that query. The
        // query's own log_comment is not looked at, because a query can come with one of its
        // own (`SETTINGS log_comment = '...'`, as dashboards write it). The query text
        // itself is not touched.
        // Two settings keep the rows read the same on every run. On several threads a query
        // with LIMIT stops at a different point each time (seen on 26.11: 2.4M to 2.8M rows
        // for the same query and table), on one thread it always stops at the same row.
        // The query condition cache remembers which granules a predicate ruled out, so a
        // second query with the same predicate would read less than it does on its own.
        // The queries run in the table's database, so that one written against the bare
        // table name finds the table, as it does on the server it was taken from.
        let mut workload = format!(
            "USE {};\nSET max_threads = 1;\nSET use_query_condition_cache = 0;\n",
            quote_ident(&self.table.database)
        );
        for _ in 0..self.runs {
            for (i, query) in self.queries.iter().enumerate() {
                workload.push_str(&format!("SET log_comment = 'chordin:{}';\n", i));
                workload.push_str(&query.sql);
                workload.push_str("\n;\n");
            }
        }
        workload.push_str("SET log_comment = '';\nSYSTEM FLUSH LOGS;\n");
        self.local.run(dir, &workload, Mode::Lenient)?;

        let read_back = format!(
            "SELECT if(query_kind = 'Set', query, '') AS set, type = 'QueryFinish' AS ok, \
             read_rows, read_bytes, ProfileEvents['SelectedMarks'] AS marks, \
             query_duration_ms AS duration_ms, exception, projections \
             FROM system.query_log \
             WHERE type != 'QueryStart' \
             ORDER BY query_start_time_microseconds, event_time_microseconds \
             FORMAT JSONEachRow SETTINGS output_format_json_quote_64bit_integers = 0;\n\
             SELECT sum(rows) AS rows, sum(bytes_on_disk) AS bytes_on_disk, count() AS parts \
             FROM system.parts WHERE active AND database = {db} AND table = {table} \
             FORMAT JSONEachRow SETTINGS output_format_json_quote_64bit_integers = 0;\n",
            db = quote_str(&self.table.database),
            table = quote_str(&self.table.name),
        );
        let out = self.local.run(dir, &read_back, Mode::Strict)?;

        let mut metrics: Vec<Option<QueryMetric>> = vec![None; self.queries.len()];
        let mut parts: Option<PartsRow> = None;
        // The query the rows now belong to: None before the first query and after the last.
        let mut current: Option<usize> = None;
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            if line.contains("\"bytes_on_disk\"") {
                parts = Some(serde_json::from_str(line).context("unexpected system.parts output")?);
                continue;
            }
            let row: LogRow = serde_json::from_str(line).context("unexpected query_log output")?;
            if !row.set.is_empty() {
                if let Some(label) = label_set(&row.set) {
                    current = label.filter(|n| *n < metrics.len());
                }
                continue;
            }
            let Some(index) = current else { continue };
            let slot = metrics[index].get_or_insert(QueryMetric {
                read_rows: 0,
                read_bytes: 0,
                marks: 0,
                selected_rows: selected[index],
                duration_ms: u64::MAX,
                error: None,
                projections: Vec::new(),
            });
            if row.ok == 1 {
                slot.read_rows = row.read_rows;
                slot.read_bytes = row.read_bytes;
                slot.marks = row.marks;
                slot.duration_ms = slot.duration_ms.min(row.duration_ms);
                // The query log names a projection as database.table.projection.
                slot.projections = row.projections.iter().map(|p| last_name(p)).collect();
            } else {
                slot.error = Some(first_line(&row.exception));
            }
        }
        let queries: Vec<QueryMetric> = metrics
            .into_iter()
            .map(|m| match m {
                Some(mut metric) => {
                    if metric.duration_ms == u64::MAX {
                        metric.duration_ms = 0;
                    }
                    metric
                }
                None => QueryMetric {
                    read_rows: 0,
                    read_bytes: 0,
                    marks: 0,
                    selected_rows: None,
                    duration_ms: 0,
                    error: Some(
                        "did not run: clickhouse-local rejected the statement before execution"
                            .to_string(),
                    ),
                    projections: Vec::new(),
                },
            })
            .collect();
        let parts = parts.ok_or_else(|| anyhow!("no system.parts row came back"))?;
        Ok(Trial {
            key: key.to_vec(),
            queries,
            rows: parts.rows,
            bytes_on_disk: parts.bytes_on_disk,
            parts: parts.parts,
            seconds: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_the_estimate_of_a_query_that_can_stop_at_its_limit() {
        assert!(stops_at_a_limit("SELECT * FROM t WHERE a = 1 LIMIT 5"));
        assert!(stops_at_a_limit(
            "WITH 1 AS one SELECT a FROM t ORDER BY b DESC\nlimit 10"
        ));
        assert!(stops_at_a_limit("SELECT TOP 5 a FROM t ORDER BY b"));
        assert!(stops_at_a_limit(
            "SELECT a FROM (SELECT a FROM t WHERE b = 1) LIMIT 3"
        ));
        assert!(!stops_at_a_limit("SELECT count() FROM t WHERE a = 1"));
        // The LIMIT of a subquery, under an outer query that reads the table.
        assert!(!stops_at_a_limit(
            "SELECT count() FROM t WHERE a IN (SELECT a FROM t LIMIT 5)"
        ));
        // A join filters one side by the other while it runs.
        assert!(!stops_at_a_limit(
            "SELECT x.a, count() FROM t x JOIN (SELECT a FROM t WHERE b < 3) y ON x.a = y.a GROUP BY x.a LIMIT 10"
        ));
        assert!(!stops_at_a_limit(
            "SELECT 'LIMIT 5' AS words, `limit` FROM t -- LIMIT 5"
        ));
    }

    #[test]
    fn names_the_columns_the_data_file_lacks() {
        let column = |name: &str, kind: &str| crate::schema::Column {
            name: name.to_string(),
            type_name: "UInt32".to_string(),
            default_kind: kind.to_string(),
            default_expression: String::new(),
            compression_codec: String::new(),
        };
        let table = Table {
            database: "d".to_string(),
            name: "t".to_string(),
            engine: "MergeTree".to_string(),
            engine_args: Vec::new(),
            partition_key: String::new(),
            sorting_key: Vec::new(),
            settings: Vec::new(),
            columns: vec![
                column("id", ""),
                column("tenant", ""),
                column("day", "MATERIALIZED"),
            ],
            clauses: Default::default(),
            projections: Vec::new(),
            notes: Vec::new(),
        };
        let file = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(column_notes(&table, &file(&["id", "tenant"])).is_empty());
        // A DEFAULT computed from a column the file has is filled in by the INSERT.
        let mut computed = table.clone();
        computed.columns.push(crate::schema::Column {
            default_expression: "id % 10".to_string(),
            ..column("bucket", "DEFAULT")
        });
        computed.columns.push(crate::schema::Column {
            default_expression: "7".to_string(),
            ..column("seven", "DEFAULT")
        });
        let notes = column_notes(&computed, &file(&["id", "tenant"]));
        assert!(
            notes[0].starts_with("the data file has no column seven:"),
            "{:?}",
            notes
        );
        // A column the file has and the table does not is no trouble on its own.
        assert!(column_notes(&table, &file(&["id", "tenant", "extra"])).is_empty());
        assert_eq!(
            column_notes(&table, &file(&["id", "Tenant"])),
            ["the data file has no column tenant: every row of the trial tables has the default value there, so a query that filters on it is not measured; the file has Tenant, which the table does not have (column names match by their exact spelling)"]
        );
    }

    #[test]
    fn reads_the_sets_of_the_workload_script() {
        assert_eq!(label_set("SET log_comment = 'chordin:12';"), Some(Some(12)));
        assert_eq!(label_set("SET log_comment = 'chordin:0'"), Some(Some(0)));
        assert_eq!(label_set("SET log_comment = '';"), Some(None));
        assert_eq!(label_set("SET max_threads = 1;"), None);
        assert_eq!(label_set("SET log_comment = 'chordin:x';"), Some(None));
    }
}
