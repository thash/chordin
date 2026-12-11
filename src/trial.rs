//! One trial: build the table with a candidate ORDER BY, load the sample, run the workload
//! and read back what each query cost.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::local::{Local, Mode};
use crate::schema::{render_key, scaled_granularity, Table};
use crate::sql::{quote_ident, quote_str};
use crate::workload::{first_line, Query};

/// How a trial is measured, in words, for the record.
pub const METHOD: [&str; 4] = [
    "every ordering gets its own table: a single-threaded INSERT that keeps the row order of the data file, then OPTIMIZE TABLE ... FINAL; the same inputs build the same table byte for byte",
    "the queries run unmodified with max_threads = 1 and use_query_condition_cache = 0, which makes the rows read the same on every run",
    "read_rows, read_bytes and marks (ProfileEvents['SelectedMarks']) come from system.query_log",
    "a query that fails under an ordering is charged the whole table for that ordering",
];

#[derive(Debug, Clone, Serialize)]
pub struct QueryMetric {
    pub read_rows: u64,
    pub read_bytes: u64,
    /// Granules selected by the primary index.
    pub marks: u64,
    /// Fastest of the runs. Noisy on a laptop; the ranking does not use it.
    pub duration_ms: u64,
    pub error: Option<String>,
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
    label: String,
    ok: u8,
    read_rows: u64,
    read_bytes: u64,
    marks: u64,
    duration_ms: u64,
    exception: String,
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
        let probe = work.join("probe");
        let describe = format!(
            "DESCRIBE file({}) FORMAT JSONEachRow;\n",
            quote_str(&data.to_string_lossy())
        );
        let out = local
            .run(&probe, &describe, Mode::Strict)
            .with_context(|| format!("clickhouse-local cannot read {}", data.display()))?;
        let mut in_file = Vec::new();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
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
        Ok(Bench {
            local,
            table,
            data,
            insert_columns,
            queries,
            runs: runs.max(1),
            work: work.to_path_buf(),
            keep,
            counter: 0,
            granule_rows: None,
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

    /// Drops the queries whose flag is false; later trials do not run them.
    pub fn retain_queries(&mut self, keep: &[bool]) {
        let mut flags = keep.iter();
        self.queries.retain(|_| *flags.next().unwrap_or(&true));
    }

    pub fn run(&mut self, key: &[String]) -> Result<Trial> {
        let started = Instant::now();
        self.counter += 1;
        let dir = self.work.join(format!("t{:04}", self.counter));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("could not clear {}", dir.display()))?;
        }
        let result = self.measure(&dir, key);
        if !self.keep {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(dir.with_extension("sql"));
        }
        let mut trial = result?;
        trial.seconds = started.elapsed().as_secs_f64();
        Ok(trial)
    }

    fn measure(&self, dir: &Path, key: &[String]) -> Result<Trial> {
        let target = self.table.qualified();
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
        let setup = format!(
            "CREATE DATABASE IF NOT EXISTS {db};\n\
             {create};\n\
             SET max_insert_threads = 1;\n\
             SET max_threads = 1;\n\
             SET input_format_parquet_preserve_order = 1;\n\
             INSERT INTO {target} ({columns}) SELECT {columns} FROM file({file});\n\
             OPTIMIZE TABLE {target} FINAL;\n",
            db = quote_ident(&self.table.database),
            create = self.table.create_sql(key, self.granule_rows),
            target = target,
            columns = columns,
            file = quote_str(&self.data.to_string_lossy()),
        );
        self.local.run(dir, &setup, Mode::Strict).with_context(|| {
            format!(
                "could not build the table with ORDER BY {}",
                render_key(key)
            )
        })?;

        // Each query runs under its own log_comment, which is how its row in the query log
        // is found again. The query text itself is not touched.
        // Two settings keep the rows read the same on every run. On several threads a query
        // with LIMIT stops at a different point each time (seen on 26.11: 2.4M to 2.8M rows
        // for the same query and table), on one thread it always stops at the same row.
        // The query condition cache remembers which granules a predicate ruled out, so a
        // second query with the same predicate would read less than it does on its own.
        let mut workload =
            String::from("SET max_threads = 1;\nSET use_query_condition_cache = 0;\n");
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
            "SELECT log_comment AS label, type = 'QueryFinish' AS ok, read_rows, read_bytes, \
             ProfileEvents['SelectedMarks'] AS marks, query_duration_ms AS duration_ms, exception \
             FROM system.query_log \
             WHERE type != 'QueryStart' AND startsWith(log_comment, 'chordin:') AND query_kind != 'Set' \
             ORDER BY event_time_microseconds \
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
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            if line.contains("\"bytes_on_disk\"") {
                parts = Some(serde_json::from_str(line).context("unexpected system.parts output")?);
                continue;
            }
            let row: LogRow = serde_json::from_str(line).context("unexpected query_log output")?;
            let index = row
                .label
                .strip_prefix("chordin:")
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| *n < metrics.len());
            let Some(index) = index else { continue };
            let slot = metrics[index].get_or_insert(QueryMetric {
                read_rows: 0,
                read_bytes: 0,
                marks: 0,
                duration_ms: u64::MAX,
                error: None,
            });
            if row.ok == 1 {
                slot.read_rows = row.read_rows;
                slot.read_bytes = row.read_bytes;
                slot.marks = row.marks;
                slot.duration_ms = slot.duration_ms.min(row.duration_ms);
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
                    duration_ms: 0,
                    error: Some(
                        "did not run: clickhouse-local rejected the statement before execution"
                            .to_string(),
                    ),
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
