//! `chordin pull`: fetches the three inputs of `chordin try` from a running server.
//!
//! chordin writes one SQL script and hands it to `clickhouse client` once. Every result goes
//! to a file through `INTO OUTFILE`, which the client writes on this machine. One run of the
//! client means one login, and the connection options, a password among them, go to the
//! client as they were typed: chordin does not read them.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};

use crate::report::{human_bytes, query_label, thousands};
use crate::run::fresh_dir;
use crate::sql::{self, display_ident, quote_ident, quote_str};
use crate::text::{shorten, Style, Tone};

/// What the script makes the server say about a table pull cannot sample.
const NOT_MERGE_TREE: &str = "chordin: not a MergeTree table";

/// Every statement of the script carries this comment. The query log keeps comments, so a
/// later pull finds the statements of an earlier one by it and leaves them out.
pub const MARKER: &str = "/* chordin pull */";

pub struct PullOptions {
    /// `table` or `db.table`, as typed.
    pub table: String,
    pub out: Option<PathBuf>,
    pub days: u32,
    pub sample_rows: u64,
    pub max_queries: usize,
    /// Shapes that ran fewer times than this are not taken.
    pub min_runs: u64,
    pub clickhouse: PathBuf,
    /// Everything after `--`: passed to `clickhouse client` untouched.
    pub client_args: Vec<String>,
}

/// The table on the server. Without a database, the server's current one is meant.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub database: Option<String>,
    pub name: String,
}

impl TableRef {
    pub fn parse(text: &str) -> Result<TableRef> {
        match sql::parse_table_ref(text) {
            Some((database, name)) => Ok(TableRef { database, name }),
            None => bail!(
                "{} is not a table name; write it as table or db.table",
                text
            ),
        }
    }

    /// The name as SQL.
    fn sql(&self) -> String {
        match &self.database {
            Some(db) => format!("{}.{}", quote_ident(db), quote_ident(&self.name)),
            None => quote_ident(&self.name),
        }
    }

    /// An expression for the name as `system.query_log` writes it in its `tables` column:
    /// `db.table`, each part in backticks only when it needs them.
    fn logged(&self) -> String {
        match &self.database {
            Some(db) => quote_str(&format!(
                "{}.{}",
                display_ident(db),
                display_ident(&self.name)
            )),
            None => format!(
                "concat(currentDatabase(), '.', {})",
                quote_str(&display_ident(&self.name))
            ),
        }
    }

    /// A condition on `system.tables` that holds for this table.
    fn in_system_tables(&self) -> String {
        match &self.database {
            Some(db) => format!(
                "database = {} AND name = {}",
                quote_str(db),
                quote_str(&self.name)
            ),
            None => format!(
                "database = currentDatabase() AND name = {}",
                quote_str(&self.name)
            ),
        }
    }

    fn display(&self) -> String {
        match &self.database {
            Some(db) => format!("{}.{}", display_ident(db), display_ident(&self.name)),
            None => display_ident(&self.name),
        }
    }

    /// The directory a pull writes to when `--out` is not given.
    fn default_dir(&self) -> PathBuf {
        let safe: String = self
            .display()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        PathBuf::from(safe.trim_start_matches('.'))
    }
}

/// The files of one pull, all in one directory.
pub struct Files {
    pub dir: PathBuf,
    pub script: PathBuf,
    pub schema: PathBuf,
    pub table: PathBuf,
    pub query_log: PathBuf,
    pub sample: PathBuf,
    pub queries: PathBuf,
}

impl Files {
    /// Removes the files of a pull by their names, and the directory when this run made it
    /// and nothing else is in it.
    fn discard(&self, directory_too: bool) {
        for path in [
            &self.script,
            &self.schema,
            &self.table,
            &self.query_log,
            &self.sample,
            &self.queries,
        ] {
            let _ = std::fs::remove_file(path);
        }
        if directory_too {
            let _ = std::fs::remove_dir(&self.dir);
        }
    }

    fn in_dir(dir: &Path) -> Files {
        Files {
            dir: dir.to_path_buf(),
            script: dir.join("pull.sql"),
            schema: dir.join("schema.sql"),
            table: dir.join("table.json"),
            query_log: dir.join("query_log.jsonl"),
            sample: dir.join("sample.parquet"),
            queries: dir.join("queries.sql"),
        }
    }
}

/// The script `clickhouse client` runs. The paths are the ones the client writes to.
pub fn script(table: &TableRef, files: &Files, opts: &PullOptions) -> String {
    let path = |p: &Path| quote_str(&p.to_string_lossy());
    let t = table.sql();
    let logged = table.logged();
    let sample_rows = opts.sample_rows.max(1);
    let having = match opts.min_runs {
        0 | 1 => String::new(),
        n => format!("\n    HAVING runs >= {}", n),
    };
    format!(
        "-- Written by chordin pull for {display}. Each result goes to a file next to this one.\n\
         \n\
         -- Stops here for a view or a Distributed table: the sample is taken by part.\n\
         SELECT throwIf(engine NOT LIKE '%MergeTree', {not_merge_tree}) {MARKER}\n\
         FROM system.tables WHERE {in_system_tables} FORMAT Null;\n\
         \n\
         SHOW CREATE TABLE {t} {MARKER}\n\
         INTO OUTFILE {schema} FORMAT TSVRaw;\n\
         \n\
         SELECT count() AS rows, greatest(1, intDiv(count(), {sample_rows})) AS every,\n\
         \x20   version() AS server_version, timezone() AS server_timezone {MARKER}\n\
         FROM {t}\n\
         INTO OUTFILE {table_json} FORMAT JSONEachRow;\n\
         \n\
         -- One row per query shape: statements that differ only in their constants are one shape.\n\
         SELECT toString(hash) AS hash, runs, last_run, example_read_rows AS read_rows,\n\
         \x20   avg_read_rows AS read_rows_avg, other_tables,\n\
         \x20   count() OVER () AS shapes, example AS query {MARKER}\n\
         FROM\n\
         (\n\
         \x20   SELECT\n\
         \x20       normalized_query_hash AS hash,\n\
         \x20       count() AS runs,\n\
         \x20       max(event_time) AS last_run,\n\
         \x20       arraySort(arrayFilter(t -> t != {logged}, groupUniqArrayArray(tables))) AS other_tables,\n\
         \x20       argMax(query, event_time_microseconds) AS example,\n\
         \x20       argMax(read_rows, event_time_microseconds) AS example_read_rows,\n\
         \x20       toUInt64(avg(read_rows)) AS avg_read_rows\n\
         \x20   FROM clusterAllReplicas(default, system.query_log)\n\
         \x20   WHERE event_date >= today() - {days}\n\
         \x20     AND type = 'QueryFinish' AND query_kind = 'Select' AND is_initial_query\n\
         \x20     AND has(tables, {logged})\n\
         \x20     AND position(query, {marker}) = 0\n\
         \x20   GROUP BY hash{having}\n\
         )\n\
         ORDER BY notEmpty(other_tables), runs DESC, last_run DESC, hash\n\
         LIMIT {max_queries}\n\
         INTO OUTFILE {query_log} FORMAT JSONEachRow;\n\
         \n\
         -- A row is taken when the hash of its position in its part falls on a multiple of N,\n\
         -- so every row has the same chance and no column has to be picked.\n\
         SELECT * {MARKER}\n\
         FROM {t}\n\
         WHERE cityHash64(_part, _part_offset)\n\
         \x20     % (SELECT greatest(1, intDiv(count(), {sample_rows})) FROM {t}) = 0\n\
         INTO OUTFILE {sample} FORMAT Parquet;\n",
        display = table.display(),
        schema = path(&files.schema),
        table_json = path(&files.table),
        query_log = path(&files.query_log),
        sample = path(&files.sample),
        marker = quote_str(MARKER),
        not_merge_tree = quote_str(NOT_MERGE_TREE),
        in_system_tables = table.in_system_tables(),
        days = opts.days,
        max_queries = opts.max_queries.max(1),
    )
}

/// A number the server printed, which JSON output quotes when it has 64 bits.
fn number<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Plain(u64),
        Quoted(String),
    }
    match Number::deserialize(d)? {
        Number::Plain(n) => Ok(n),
        Number::Quoted(s) => s.trim().parse().map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TableInfo {
    #[serde(deserialize_with = "number")]
    pub rows: u64,
    /// The sample holds one row in this many.
    #[serde(deserialize_with = "number")]
    pub every: u64,
    #[serde(default)]
    pub server_version: String,
    #[serde(default)]
    pub server_timezone: String,
}

/// One query shape from the query log.
#[derive(Debug, Clone, Deserialize)]
pub struct Shape {
    pub hash: String,
    #[serde(deserialize_with = "number")]
    pub runs: u64,
    pub last_run: String,
    /// Rows the server read for the statement in `query`.
    #[serde(default, deserialize_with = "number")]
    pub read_rows: u64,
    /// Rows a run of the shape read on the server, on average.
    #[serde(default, deserialize_with = "number")]
    pub read_rows_avg: u64,
    #[serde(default)]
    pub other_tables: Vec<String>,
    /// How many shapes the log had before the limit.
    #[serde(deserialize_with = "number")]
    pub shapes: u64,
    pub query: String,
}

pub fn parse_shapes(text: &str) -> Result<Vec<Shape>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).context("unexpected line in query_log.jsonl"))
        .collect()
}

/// `30 days`, or `day` for one.
fn days_text(days: u32) -> String {
    match days {
        1 => "day".to_string(),
        n => format!("{} days", n),
    }
}

/// The statement as it goes into the queries file: no semicolon at its end, since the file
/// puts its own on the next line, where a trailing `--` comment cannot swallow it.
fn statement(query: &str) -> &str {
    let mut text = query.trim();
    while let Some(rest) = text.strip_suffix(';') {
        text = rest.trim_end();
    }
    text
}

/// The text of `queries.sql`: the shapes that read this table alone, most frequent first,
/// each with its number of runs as weight. The shapes that were left out follow as comments.
pub fn queries_file(table: &TableRef, days: u32, timezone: &str, shapes: &[Shape]) -> String {
    let (kept, left_out): (Vec<&Shape>, Vec<&Shape>) =
        shapes.iter().partition(|s| s.other_tables.is_empty());
    let mut out = format!(
        "-- SELECT statements on {} from system.query_log, last {}, pulled by chordin {}.\n\
         -- One statement per query shape, with the constants of its latest run.\n\
         -- The weight is the number of times the shape ran.\n",
        table.display(),
        days_text(days),
        env!("CARGO_PKG_VERSION"),
    );
    // The times are the server's.
    let zone = match timezone {
        "" => String::new(),
        zone => format!(" {}", zone),
    };
    for shape in &kept {
        out.push_str(&format!(
            "\n-- weight: {}  (last run {}{})\n{}\n;\n",
            shape.runs,
            shape.last_run,
            zone,
            statement(&shape.query)
        ));
    }
    if !left_out.is_empty() {
        out.push_str("\n-- Left out, because they read other tables as well:\n");
        for shape in &left_out {
            out.push_str(&format!(
                "--   {} {}, with {}: {}\n",
                shape.runs,
                if shape.runs == 1 { "run" } else { "runs" },
                shape.other_tables.join(", "),
                crate::workload::first_line(&sql::squeeze(&shape.query))
            ));
        }
    }
    out
}

/// What a pull brought back.
pub struct Pulled {
    pub table: TableRef,
    pub files: Files,
    pub info: TableInfo,
    pub sample_rows: u64,
    pub sample_bytes: u64,
    pub days: u32,
    pub shapes: Vec<Shape>,
}

impl Pulled {
    fn kept(&self) -> impl Iterator<Item = &Shape> {
        self.shapes.iter().filter(|s| s.other_tables.is_empty())
    }

    fn left_out(&self) -> impl Iterator<Item = &Shape> {
        self.shapes.iter().filter(|s| !s.other_tables.is_empty())
    }

    /// The `chordin try` command for these files.
    pub fn next_command(&self) -> Vec<String> {
        let mut words: Vec<String> = vec!["chordin".into(), "try".into()];
        for (flag, path) in [
            ("--schema", &self.files.schema),
            ("--data", &self.files.sample),
            ("--queries", &self.files.queries),
        ] {
            words.push(flag.into());
            words.push(shell_word(&path.to_string_lossy()));
        }
        // The whole table needs no scaling of the granules.
        if self.sample_rows < self.info.rows {
            words.push("--table-rows".into());
            words.push(self.info.rows.to_string());
        }
        words
    }

    /// `chordin try` reads a time without a zone as UTC. True when the server reads it in
    /// another zone, so that such a time in a query means another moment locally.
    fn other_zone(&self) -> bool {
        let zone = self.info.server_timezone.as_str();
        !(zone.is_empty() || zone == "UTC" || zone == "Etc/UTC")
    }
}

/// The word as a shell takes it: bare when that is safe, in single quotes otherwise.
fn shell_word(word: &str) -> String {
    let bare = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./=:@%+,".contains(c));
    if bare {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn client_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.ends_with("-client") {
        cmd.arg("client");
    }
    cmd
}

/// Runs the script through `clickhouse client`. The client keeps the terminal: a password
/// prompt and the browser login of `--login` work as they do when the client is run by hand.
/// What it writes to stderr is passed on line by line and kept, so that a known failure can
/// be explained.
fn run_client(opts: &PullOptions, script: &Path) -> Result<()> {
    let mut cmd = client_command(&opts.clickhouse);
    cmd.args(&opts.client_args)
        .arg("--queries-file")
        .arg(script)
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "could not run `{} client`; install ClickHouse or pass --clickhouse-path <path>",
            opts.clickhouse.display()
        )
    })?;
    let mut said = String::new();
    if let Some(stderr) = child.stderr.take() {
        for line in BufReader::new(stderr).split(b'\n') {
            let line = String::from_utf8_lossy(&line?).into_owned();
            eprintln!("{}", sql::printable(&line));
            said.push_str(&line);
            said.push('\n');
        }
    }
    let status = child.wait()?;
    if status.success() {
        return Ok(());
    }
    match explain(&said) {
        Some(hint) => bail!("clickhouse client failed. {}", hint),
        None => bail!("clickhouse client failed; its message is above"),
    }
}

/// A sentence for the failures chordin knows the reason of.
fn explain(stderr: &str) -> Option<&'static str> {
    if stderr.contains("CLUSTER_DOESNT_EXIST") {
        Some(
            "chordin reads system.query_log through the cluster named `default`, which \
             ClickHouse Cloud and a server with the stock configuration have. This server has \
             no cluster of that name, and chordin pull does not support it.",
        )
    } else if stderr.contains("ACCESS_DENIED") {
        Some(
            "The user needs SELECT on the table and on system.query_log, and the REMOTE \
             privilege for reading the query log of every replica.",
        )
    } else if stderr.contains("is not supported for conversion into Parquet") {
        Some(
            "The sample is written as a Parquet file, and Parquet cannot hold a column of \
             this type (AggregateFunction columns, as in the target of a materialized \
             view). chordin pull cannot take a sample of this table.",
        )
    } else if stderr.contains(NOT_MERGE_TREE) {
        Some(
            "The table has to be in the MergeTree family, because the sample is taken by \
             part. For a materialized view or a Distributed table, pull the table that \
             holds the rows.",
        )
    } else {
        None
    }
}

/// The rows of a Parquet file, which `clickhouse local` reads from the file's footer.
fn parquet_rows(bin: &Path, file: &Path) -> Result<u64> {
    let work = fresh_dir(&std::env::temp_dir())?;
    let mut cmd = Command::new(bin);
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.ends_with("-local") {
        cmd.arg("local");
    }
    let out = cmd
        .arg("--path")
        .arg(&work)
        .arg("--query")
        .arg(format!(
            "SELECT count() FROM file({}, Parquet)",
            quote_str(&file.to_string_lossy())
        ))
        .stdin(Stdio::null())
        .output();
    // The directory holds nothing but what clickhouse local put there for this one query.
    let _ = std::fs::remove_dir_all(&work);
    let out = out.context("could not run clickhouse local")?;
    if !out.status.success() {
        bail!(
            "could not read {}:\n{}",
            file.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .with_context(|| format!("could not count the rows of {}", file.display()))
}

/// The directory to write to: a new one, or an empty one that is there already. Nothing
/// that exists is overwritten, by chordin or by the client.
fn prepare_dir(dir: &Path) -> Result<()> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                bail!(
                    "{} is not empty; pass another directory with --out",
                    dir.display()
                );
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display())),
        Err(error) => Err(error).with_context(|| format!("could not use {}", dir.display())),
    }
}

pub fn pull(opts: &PullOptions) -> Result<Pulled> {
    let table = TableRef::parse(&opts.table)?;
    let dir = opts.out.clone().unwrap_or_else(|| table.default_dir());
    let created = !dir.exists();
    prepare_dir(&dir)?;
    // INTO OUTFILE takes the path as the client sees it, and the client may be given
    // another working directory by its own options.
    let absolute =
        std::fs::canonicalize(&dir).with_context(|| format!("could not use {}", dir.display()))?;
    let written = Files::in_dir(&absolute);
    std::fs::write(&written.script, script(&table, &written, opts))
        .with_context(|| format!("could not write {}", written.script.display()))?;

    if let Err(error) = run_client(opts, &written.script) {
        // A run that failed leaves nothing behind, so that the same command can be run again.
        written.discard(created);
        return Err(error);
    }

    let read = |path: &Path| {
        std::fs::read_to_string(path)
            .with_context(|| format!("the client did not write {}", path.display()))
    };
    let info: TableInfo = serde_json::from_str(read(&written.table)?.trim())
        .with_context(|| format!("unexpected content in {}", written.table.display()))?;
    let shapes = parse_shapes(&read(&written.query_log)?)?;
    std::fs::write(
        &written.queries,
        queries_file(&table, opts.days, &info.server_timezone, &shapes),
    )
    .with_context(|| format!("could not write {}", written.queries.display()))?;
    let sample_rows = parquet_rows(&opts.clickhouse, &written.sample)?;
    let sample_bytes = std::fs::metadata(&written.sample)
        .map(|m| m.len())
        .unwrap_or(0);

    Ok(Pulled {
        table,
        // The report names the files the way the directory was given.
        files: Files::in_dir(&dir),
        info,
        sample_rows,
        sample_bytes,
        days: opts.days,
        shapes,
    })
}

/// Queries listed in the summary before "and N more".
const LISTED: usize = 12;

/// What was pulled, and the command that uses it.
pub fn render(pulled: &Pulled, style: Style) -> String {
    let file = |path: &Path| {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let kept: Vec<&Shape> = pulled.kept().collect();
    let left_out: Vec<&Shape> = pulled.left_out().collect();
    let runs: u64 = kept.iter().map(|s| s.runs).sum();
    let total_shapes = pulled.shapes.first().map_or(0, |s| s.shapes);

    let mut out = String::new();
    let mut head = format!(
        "chordin {}  ·  pull {}",
        env!("CARGO_PKG_VERSION"),
        sql::printable(&pulled.table.display())
    );
    if !pulled.info.server_version.is_empty() {
        head.push_str(&format!(
            "  ·  ClickHouse {}",
            sql::printable(&pulled.info.server_version)
        ));
    }
    out.push_str(&style.paint(Tone::Bold, &head));
    out.push_str("\n\n");

    let sample = if pulled.sample_rows >= pulled.info.rows {
        format!("all {} rows", thousands(pulled.sample_rows))
    } else {
        format!(
            "{} of {} rows, 1 in {}",
            thousands(pulled.sample_rows),
            thousands(pulled.info.rows),
            pulled.info.every
        )
    };
    let queries = if kept.is_empty() {
        format!(
            "no SELECT on this table in system.query_log, last {}",
            days_text(pulled.days)
        )
    } else {
        format!(
            "{} {}, {} {} in the last {}",
            kept.len(),
            if kept.len() == 1 { "query" } else { "queries" },
            thousands(runs),
            if runs == 1 { "run" } else { "runs" },
            days_text(pulled.days)
        )
    };
    let rows = [
        (
            file(&pulled.files.schema),
            "CREATE TABLE statement".to_string(),
        ),
        (
            file(&pulled.files.sample),
            format!("{}  ·  {}", sample, human_bytes(pulled.sample_bytes)),
        ),
        (file(&pulled.files.queries), queries),
    ];
    let width = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    for (name, what) in &rows {
        out.push_str(&format!(
            "  {}{}  {}\n",
            style.paint(Tone::Bold, name),
            " ".repeat(width - name.len()),
            what
        ));
    }
    let dim = |out: &mut String, line: String| {
        out.push_str(&style.paint(Tone::Dim, &line));
        out.push('\n');
    };
    dim(&mut out, format!("  in {}", pulled.files.dir.display()));

    if !kept.is_empty() {
        out.push('\n');
        out.push_str(&style.paint(Tone::Bold, "queries"));
        dim(&mut out, "  how often each one ran".to_string());
        let digits = kept
            .iter()
            .map(|s| thousands(s.runs).len())
            .max()
            .unwrap_or(1);
        for shape in kept.iter().take(LISTED) {
            let runs = thousands(shape.runs);
            out.push_str(&format!(
                "  {}{}×  {}\n",
                " ".repeat(digits - runs.len()),
                runs,
                sql::printable(&shorten(&query_label(&shape.query), 84))
            ));
        }
        if kept.len() > LISTED {
            dim(&mut out, format!("  and {} more", kept.len() - LISTED));
        }
        if total_shapes > pulled.shapes.len() as u64 {
            dim(
                &mut out,
                format!(
                    "  the log has {} query shapes on this table; the most frequent were taken",
                    thousands(total_shapes)
                ),
            );
        }
    }
    if !left_out.is_empty() {
        dim(
            &mut out,
            format!(
                "  left out: {} that read other tables as well",
                if left_out.len() == 1 {
                    "1 query shape".to_string()
                } else {
                    format!("{} query shapes", left_out.len())
                }
            ),
        );
    }

    out.push('\n');
    out.push_str(&style.paint(Tone::Bold, "next"));
    out.push('\n');
    if kept.is_empty() {
        out.push_str(&format!(
            "  Write the SELECT statements you run on this table to {}, then:\n",
            pulled.files.queries.display()
        ));
    }
    let words = pulled.next_command();
    // `chordin try`, then one option per line.
    let mut lines: Vec<String> = vec![words[..2].join(" ")];
    for pair in words[2..].chunks(2) {
        lines.push(pair.join(" "));
    }
    for (i, line) in lines.iter().enumerate() {
        let indent = if i == 0 { "  " } else { "      " };
        let end = if i + 1 < lines.len() { " \\" } else { "" };
        out.push_str(&format!(
            "{}{}{}\n",
            indent,
            style.paint(Tone::Sql, line),
            end
        ));
    }
    if pulled.other_zone() {
        out.push('\n');
        dim(
            &mut out,
            format!(
                "  The server's time zone is {}, and chordin try reads times as UTC. A query that\n  \
                 compares a time with a constant, like '2026-01-02 03:00:00', can read other rows\n  \
                 in the trial than it reads on the server.",
                sql::printable(&pulled.info.server_timezone)
            ),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(table: &str) -> PullOptions {
        PullOptions {
            table: table.to_string(),
            out: None,
            days: 30,
            sample_rows: 5_000_000,
            max_queries: 50,
            min_runs: 1,
            clickhouse: PathBuf::from("clickhouse"),
            client_args: Vec::new(),
        }
    }

    #[test]
    fn table_names() {
        let t = TableRef::parse("db.events").unwrap();
        assert_eq!(t.sql(), "`db`.`events`");
        assert_eq!(t.logged(), "'db.events'");
        assert_eq!(t.default_dir(), PathBuf::from("db.events"));

        let t = TableRef::parse("events").unwrap();
        assert_eq!(t.sql(), "`events`");
        assert_eq!(t.logged(), "concat(currentDatabase(), '.', 'events')");

        // A name that needs quoting is quoted in the log as well, and never becomes a path
        // out of the current directory.
        let t = TableRef::parse("`my db`.`../x`").unwrap();
        assert_eq!(t.sql(), "`my db`.`../x`");
        assert_eq!(t.logged(), "'`my db`.`../x`'");
        assert_eq!(t.default_dir(), PathBuf::from("_my_db_._.._x_"));

        assert!(TableRef::parse("db.events; DROP TABLE x").is_err());
        assert!(TableRef::parse("a.b.c").is_err());
        assert!(TableRef::parse("").is_err());
    }

    #[test]
    fn script_reads_everything_in_one_run() {
        let table = TableRef::parse("db.events").unwrap();
        let files = Files::in_dir(Path::new("/tmp/it's here"));
        let text = script(&table, &files, &options("db.events"));
        // A check of the engine, then four statements that each write a file. All of them
        // carry the marker.
        let statements = sql::split_statements(&text);
        assert_eq!(statements.len(), 5);
        assert!(statements[0].contains("database = 'db' AND name = 'events'"));
        for statement in &statements {
            assert!(statement.contains(MARKER), "{}", statement);
        }
        for statement in &statements[1..] {
            assert!(statement.contains("INTO OUTFILE '/tmp/it\\'s here/"));
        }
        assert!(text.contains("SHOW CREATE TABLE `db`.`events`"));
        assert!(text.contains("has(tables, 'db.events')"));
        assert!(text.contains("event_date >= today() - 30"));
        assert!(text.contains("clusterAllReplicas(default, system.query_log)"));
        assert!(text.contains("intDiv(count(), 5000000)"));
        assert!(text.contains("LIMIT 50"));
        assert!(!text.contains("HAVING"));

        // --min-runs drops the shapes that ran less often, on the server.
        let mut opts = options("db.events");
        opts.min_runs = 3;
        assert!(script(&table, &files, &opts).contains("GROUP BY hash\n    HAVING runs >= 3\n"));
    }

    fn shape(runs: u64, query: &str, other: &[&str]) -> Shape {
        Shape {
            hash: "1".to_string(),
            runs,
            last_run: "2026-01-02 03:04:05".to_string(),
            read_rows: 1000,
            read_rows_avg: 900,
            other_tables: other.iter().map(|s| s.to_string()).collect(),
            shapes: 3,
            query: query.to_string(),
        }
    }

    #[test]
    fn query_log_lines() {
        // 64-bit numbers arrive quoted, smaller ones do not.
        let text = r#"{"hash":"75","runs":"12","last_run":"2026-01-02 03:04:05","other_tables":[],"shapes":"2","query":"SELECT 1"}
{"hash":"76","runs":3,"last_run":"2026-01-01 00:00:00","other_tables":["db.users"],"shapes":2,"query":"SELECT 2"}
"#;
        let shapes = parse_shapes(text).unwrap();
        assert_eq!(shapes.len(), 2);
        assert_eq!(shapes[0].runs, 12);
        assert_eq!(shapes[1].other_tables, vec!["db.users"]);
        assert!(parse_shapes("not json\n").is_err());
    }

    #[test]
    fn queries_file_is_one_the_workload_reads_back() {
        let table = TableRef::parse("db.events").unwrap();
        let shapes = [
            shape(40, "SELECT count() FROM db.events WHERE a = ';' ;\n", &[]),
            shape(
                7,
                "SELECT 1 FROM db.events -- weight: 99, not this one",
                &[],
            ),
            shape(
                5,
                "SELECT 1 FROM db.events JOIN db.users USING id",
                &["db.users"],
            ),
        ];
        let text = queries_file(&table, 30, "UTC", &shapes);
        let (queries, notes) = crate::workload::parse(&text);
        assert!(notes.is_empty());
        assert_eq!(queries.len(), 2);
        assert_eq!(
            queries[0].sql,
            "SELECT count() FROM db.events WHERE a = ';'"
        );
        assert_eq!(queries[0].weight, 40.0);
        // The comment at the end of a statement does not take the semicolon with it.
        assert_eq!(queries[1].weight, 7.0);
        assert!(text.contains("--   5 runs, with db.users: SELECT 1 FROM db.events JOIN"));
        assert!(text.contains("-- weight: 40  (last run 2026-01-02 03:04:05 UTC)\n"));
    }

    #[test]
    fn next_command_and_summary() {
        let table = TableRef::parse("db.events").unwrap();
        let mut pulled = Pulled {
            table,
            files: Files::in_dir(Path::new("my dir")),
            info: TableInfo {
                rows: 30_000_000,
                every: 6,
                server_version: "26.8.1".to_string(),
                server_timezone: "UTC".to_string(),
            },
            sample_rows: 5_000_100,
            sample_bytes: 300 << 20,
            days: 30,
            shapes: vec![
                shape(40, "SELECT count() FROM db.events WHERE a = 1", &[]),
                shape(
                    5,
                    "SELECT 1 FROM db.events JOIN db.users USING id",
                    &["db.users"],
                ),
            ],
        };
        assert_eq!(
            pulled.next_command().join(" "),
            "chordin try --schema 'my dir/schema.sql' --data 'my dir/sample.parquet' \
             --queries 'my dir/queries.sql' --table-rows 30000000"
        );
        let text = render(&pulled, Style { color: false });
        assert!(text.contains("pull db.events  ·  ClickHouse 26.8.1"));
        assert!(text.contains("5,000,100 of 30,000,000 rows, 1 in 6  ·  300.0 MiB"));
        assert!(text.contains("1 query, 40 runs in the last 30 days"));
        assert!(text.contains("  40×  WHERE a = 1\n"));
        assert!(text.contains("left out: 1 query shape that read other tables as well"));
        assert!(text.contains("      --table-rows 30000000\n"));
        assert!(!text.contains("time zone"));

        // A server in another zone: the report says what that means for the trial.
        pulled.info.server_timezone = "Asia/Tokyo".to_string();
        let text = render(&pulled, Style { color: false });
        assert!(text
            .contains("The server's time zone is Asia/Tokyo, and chordin try reads times as UTC."));
        pulled.info.server_timezone = "UTC".to_string();

        // The whole table: no --table-rows. No queries: the report says what to do.
        pulled.sample_rows = 30_000_000;
        pulled.shapes.clear();
        assert!(!pulled.next_command().contains(&"--table-rows".to_string()));
        let text = render(&pulled, Style { color: false });
        assert!(text.contains("all 30,000,000 rows"));
        assert!(text.contains("no SELECT on this table in system.query_log, last 30 days"));
        pulled.days = 1;
        let text = render(&pulled, Style { color: false });
        assert!(text.contains("no SELECT on this table in system.query_log, last day"));
        assert!(text.contains("Write the SELECT statements you run on this table to"));
    }

    #[test]
    fn known_failures() {
        assert!(explain("Code: 701. ... (CLUSTER_DOESNT_EXIST)")
            .unwrap()
            .contains("cluster named `default`"));
        assert!(explain("Code: 497. ... (ACCESS_DENIED)")
            .unwrap()
            .contains("REMOTE"));
        assert!(explain(
            "Code: 395. DB::Exception: chordin: not a MergeTree table: while executing"
        )
        .unwrap()
        .contains("MergeTree family"));
        assert!(explain("Code: 60. Table does not exist").is_none());
    }
}
