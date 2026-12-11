//! The search itself: which orderings get tried, in which order, and what is kept.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::local::Local;
use crate::report::{pct, score};
use crate::schema::{render_key, Table};
use crate::search;
use crate::sql;
use crate::trial::{Bench, Trial};
use crate::workload::{self, first_line, Query};

pub struct TryOptions {
    pub schema: PathBuf,
    pub data: PathBuf,
    pub queries: PathBuf,
    pub table: Option<String>,
    /// Key expressions to permute. Empty: found from the workload.
    pub columns: Vec<String>,
    pub depth: usize,
    pub max_trials: u64,
    pub runs: usize,
    /// Rows in the real table, when the data file is a sample of it.
    pub table_rows: Option<u64>,
    pub work_dir: Option<PathBuf>,
    pub keep: bool,
    pub clickhouse: PathBuf,
    pub quiet: bool,
}

/// What ran and with which inputs: the part of the record that lets a reader repeat the run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    /// Version of chordin.
    pub chordin: String,
    /// What `clickhouse local --version` printed.
    pub clickhouse: String,
    /// UTC, `2026-12-11T05:40:12Z`.
    pub started_at: String,
    pub schema: String,
    pub data: String,
    pub queries: String,
    /// The `--columns` given; empty when the candidates were found from the queries.
    pub columns: Vec<String>,
    pub depth: usize,
    pub max_trials: u64,
    pub runs: usize,
    /// Rows of the real table, when the data file was declared a sample of it.
    pub table_rows: Option<u64>,
    /// Rows per granule in the trial tables.
    pub granule_rows: u64,
}

pub struct Outcome {
    pub run: RunInfo,
    pub table: Table,
    /// The queries that were measured (those that fail locally are left out).
    pub queries: Vec<Query>,
    /// Every ordering that was tried, in the order it was tried.
    pub trials: Vec<Trial>,
    /// The ORDER BY the table has today.
    pub current: Vec<String>,
    /// Rows of the sample once loaded into the table.
    pub total_rows: u64,
    pub notes: Vec<String>,
    pub seconds: f64,
    /// The work directory, when it is still there after the run.
    pub work_dir: Option<PathBuf>,
}

/// A single-column key counts as pruning when some query reads at most this share of what
/// it reads with no key at all.
const PRUNES_BELOW: f64 = 0.9;

pub fn try_orderings(opts: &TryOptions) -> Result<Outcome> {
    let started = Instant::now();
    let (work, temporary) = match &opts.work_dir {
        Some(dir) => (dir.clone(), false),
        None => (
            std::env::temp_dir().join(format!("chordin-{}", std::process::id())),
            true,
        ),
    };
    let mut result = explore(opts, &work, started);
    if temporary && !opts.keep {
        let _ = std::fs::remove_dir_all(&work);
    } else if let Ok(outcome) = &mut result {
        outcome.work_dir = Some(work);
    }
    result
}

/// How the run reports on stderr while it works.
#[derive(Clone, Copy, PartialEq)]
enum Progress {
    Quiet,
    /// One line per trial: what a log file or an agent reading the output wants.
    Lines,
    /// One line that is redrawn: what a person watching a terminal wants.
    Live,
}

struct Runner<'a> {
    bench: Bench<'a>,
    trials: Vec<Trial>,
    total_rows: u64,
    progress: Progress,
    /// The least read so far and the ordering that reads it.
    best: Option<(f64, Vec<String>)>,
}

/// The live line stays below this many characters, so that it does not wrap in a terminal
/// of ordinary width (a wrapped line cannot be redrawn in place).
const LIVE_WIDTH: usize = 96;

impl Runner<'_> {
    fn say(&self, message: &str) {
        match self.progress {
            Progress::Quiet => {}
            Progress::Lines => eprintln!("{}", message),
            Progress::Live => eprintln!("\r\x1b[2K{}", message),
        }
    }

    /// Redraws the live line: the trial about to run, the best ordering so far and a
    /// guess at the time the stage still takes.
    fn announce(&self, key: &[String], position: &str, left: usize) {
        if self.progress != Progress::Live {
            return;
        }
        let mut line = format!("  {}", position);
        if let Some((share, best)) = &self.best {
            line.push_str(&format!(
                "  ·  least read so far {} {}",
                pct(*share),
                render_key(best)
            ));
        }
        line.push_str(&format!("  ·  now {}", render_key(key)));
        if left >= 5 && !self.trials.is_empty() {
            let mean =
                self.trials.iter().map(|t| t.seconds).sum::<f64>() / self.trials.len() as f64;
            line.push_str(&format!("  ·  {}", time_left(mean * (left + 1) as f64)));
        }
        if line.chars().count() > LIVE_WIDTH {
            line = line.chars().take(LIVE_WIDTH - 1).collect();
            line.push('…');
        }
        eprint!("\r\x1b[2K{}", line);
        let _ = std::io::stderr().flush();
    }

    fn finished(&mut self, trial: &Trial, position: &str) {
        let share = score(trial, self.bench.queries(), self.total_rows);
        if self.best.as_ref().is_none_or(|(least, _)| share < *least) {
            self.best = Some((share, trial.key.clone()));
        }
        if self.progress == Progress::Lines {
            eprintln!(
                "  {:>9}  read {:>6}  {:>5.1}s  ORDER BY {}",
                position,
                pct(share),
                trial.seconds,
                render_key(&trial.key)
            );
        }
    }

    /// Measures the ordering unless it was measured already. Returns its index in `trials`.
    /// `left` is the number of trials of the same stage that come after this one.
    fn run(&mut self, key: &[String], position: &str, left: usize) -> Result<usize> {
        if let Some(index) = self.trials.iter().position(|t| t.key == key) {
            return Ok(index);
        }
        self.announce(key, position, left);
        let trial = self.bench.run(key)?;
        self.finished(&trial, position);
        self.trials.push(trial);
        Ok(self.trials.len() - 1)
    }

    /// Removes the live line once the last trial is done.
    fn close(&self) {
        if self.progress == Progress::Live {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

/// `about 20 s left` below a minute (in steps of five seconds), `about 3 min left` above.
fn time_left(seconds: f64) -> String {
    if seconds < 57.5 {
        let steps = (seconds / 5.0).round().max(1.0) as u64;
        format!("about {} s left", steps * 5)
    } else {
        format!("about {} min left", (seconds / 60.0).round() as u64)
    }
}

/// `2026-12-11T05:40:12Z` for seconds since 1970-01-01 UTC.
fn utc(seconds: u64) -> String {
    // Days to a calendar date, after Howard Hinnant's civil_from_days.
    let days = (seconds / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let time = seconds % 86_400;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

fn explore(opts: &TryOptions, work: &Path, started: Instant) -> Result<Outcome> {
    let started_at = utc(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0));
    let local = Local::new(&opts.clickhouse, work)?;
    let clickhouse = local.version()?;
    let table = Table::load(&local, work, &opts.schema, opts.table.as_deref())?;
    let (queries, mut notes) = workload::load(&opts.queries)?;
    if queries.is_empty() {
        bail!("no SELECT statement in {}", opts.queries.display());
    }
    notes.extend(table.notes.iter().cloned());
    let current = table.sorting_key.clone();
    let explicit = !opts.columns.is_empty();
    if table.fixed_key_set() && explicit {
        bail!(
            "the ORDER BY of a {} table decides which rows are the same row, so chordin only \
             reorders its existing key columns; --columns cannot be used with it",
            table.engine
        );
    }

    let mut bench = Bench::new(
        &local, &table, &opts.data, queries, opts.runs, work, opts.keep,
    )?;
    let mut granule_rows = table.index_granularity();
    if let Some(table_rows) = opts.table_rows {
        let (sample_rows, scaled) = bench.sample_of(table_rows)?;
        let base = table.index_granularity();
        granule_rows = scaled;
        if granule_rows == base {
            notes.push(format!(
                "--table-rows {} is not more than the {} rows of the data file; granules stay at {} rows",
                table_rows, sample_rows, base
            ));
        } else {
            notes.push(format!(
                "granules hold {} rows instead of {}: the data file has {} of the table's {} rows, and a granule covers the same share of the data as on the real table",
                granule_rows, base, sample_rows, table_rows
            ));
        }
    }
    let progress = if opts.quiet {
        Progress::Quiet
    } else if std::io::stderr().is_terminal() {
        Progress::Live
    } else {
        Progress::Lines
    };
    let mut runner = Runner {
        bench,
        trials: Vec::new(),
        total_rows: 0,
        progress,
        best: None,
    };

    // The ordering the table has today. A query that fails here is taken as one that cannot
    // run locally at all (a table that is not there, a function this build lacks), so it
    // leaves the workload now.
    runner.say(&format!(
        "{}.{}: current ORDER BY {}",
        table.database,
        table.name,
        render_key(&current)
    ));
    runner.announce(&current, "current", 0);
    let mut first = runner.bench.run(&current)?;
    let ok: Vec<bool> = first.queries.iter().map(|m| m.error.is_none()).collect();
    for (query, metric) in runner.bench.queries().iter().zip(&first.queries) {
        if let Some(error) = &metric.error {
            notes.push(format!(
                "{} left out of the workload: {}",
                query.label, error
            ));
        }
    }
    if ok.iter().any(|o| !*o) {
        runner.bench.retain_queries(&ok);
        let mut flags = ok.iter();
        first.queries.retain(|_| *flags.next().unwrap_or(&true));
    }
    if runner.bench.queries().is_empty() {
        bail!(
            "none of the queries runs against the local table:\n{}",
            notes.join("\n")
        );
    }
    if first.rows == 0 {
        bail!("{} loaded 0 rows into the table", opts.data.display());
    }
    runner.total_rows = first.rows;
    runner.finished(&first, "current");
    runner.trials.push(first);

    if table.fixed_key_set() {
        let n = current.len();
        let total = search::count(n, n);
        if total > opts.max_trials {
            bail!(
                "the {} key columns can be ordered in {} ways, more than --max-trials {}",
                n,
                total,
                opts.max_trials
            );
        }
        notes.push(format!(
            "{} decides which rows are the same row by its ORDER BY, so only the order of the existing key columns was varied",
            table.engine
        ));
        let keys = search::permutations(&current, n);
        for (i, key) in keys.iter().enumerate() {
            runner.run(
                key,
                &format!("{}/{}", i + 1, keys.len()),
                keys.len() - i - 1,
            )?;
        }
    } else {
        // What every query reads with no key at all: the yardstick for "does this column prune".
        let no_key: Vec<String> = Vec::new();
        let reference = runner.run(&no_key, "no key", 0)?;

        let atoms: Vec<String> = if explicit {
            opts.columns.clone()
        } else {
            let queries = runner.bench.queries();
            let mut atoms: Vec<String> = table
                .columns
                .iter()
                .filter(|c| {
                    c.can_be_key() && queries.iter().any(|q| sql::mentions(&q.sql, &c.name))
                })
                .map(|c| c.name.clone())
                .collect();
            // Expressions of the current key over those columns, e.g. toStartOfMonth(date).
            for expr in &current {
                let is_column = table.columns.iter().any(|c| &c.name == expr);
                let over_mentioned = atoms.iter().any(|a| sql::mentions(expr, a));
                if !is_column && over_mentioned && !atoms.contains(expr) {
                    atoms.push(expr.clone());
                }
            }
            atoms
        };
        if atoms.is_empty() {
            notes.push(
                "the queries mention no column that can be a sorting key; pass --columns"
                    .to_string(),
            );
        } else {
            runner.say(&format!("single columns: {}", atoms.join(", ")));
        }
        let mut useful: Vec<String> = Vec::new();
        let mut rejected: Vec<String> = Vec::new();
        for (i, atom) in atoms.iter().enumerate() {
            let position = format!("{}/{}", i + 1, atoms.len());
            let left = atoms.len() - i - 1;
            match runner.run(std::slice::from_ref(atom), &position, left) {
                Ok(index) => {
                    let total_rows = runner.total_rows;
                    let prunes = runner.trials[index]
                        .queries
                        .iter()
                        .zip(&runner.trials[reference].queries)
                        .any(|(m, base)| {
                            // A query that reads nothing even without a key cannot tell
                            // the columns apart, and a failed query pruned nothing.
                            let without_key = base.charged_rows(total_rows);
                            m.error.is_none()
                                && without_key > 0
                                && (m.read_rows as f64) <= PRUNES_BELOW * (without_key as f64)
                        });
                    if explicit || prunes {
                        useful.push(atom.clone());
                    }
                }
                Err(error) if !explicit => {
                    notes.push(format!(
                        "{} cannot be a sorting key here: {}",
                        atom,
                        first_line(&format!("{:#}", error))
                    ));
                    rejected.push(atom.clone());
                }
                Err(error) => return Err(error),
            }
        }
        let no_gain: Vec<&str> = atoms
            .iter()
            .filter(|a| !useful.contains(*a) && !rejected.contains(*a))
            .map(|a| a.as_str())
            .collect();
        if !no_gain.is_empty() {
            notes.push(format!(
                "not combined further, no query reads less with them as the key: {}",
                no_gain.join(", ")
            ));
        }

        let wanted = opts.depth.min(useful.len());
        let mut depth = wanted;
        while depth >= 2 && search::count_range(useful.len(), 2, depth) > opts.max_trials {
            depth -= 1;
        }
        if depth < wanted {
            notes.push(format!(
                "stopped at {} key columns instead of {}: {} columns give {} orderings up to {} columns, more than --max-trials {}",
                depth,
                wanted,
                useful.len(),
                search::count_range(useful.len(), 2, wanted),
                wanted,
                opts.max_trials
            ));
        }
        if depth >= 2 {
            let mut keys = Vec::new();
            for len in 2..=depth {
                keys.extend(search::permutations(&useful, len));
            }
            runner.say(&format!(
                "{} orderings of 2 to {} of: {}",
                keys.len(),
                depth,
                useful.join(", ")
            ));
            for (i, key) in keys.iter().enumerate() {
                runner.run(
                    key,
                    &format!("{}/{}", i + 1, keys.len()),
                    keys.len() - i - 1,
                )?;
            }
        }
    }
    runner.close();

    let Runner {
        bench,
        trials,
        total_rows,
        ..
    } = runner;
    let queries = bench.queries().to_vec();
    drop(bench);
    // Queries that ran under the current ordering but failed under another one.
    for (i, query) in queries.iter().enumerate() {
        let failed: Vec<&Trial> = trials
            .iter()
            .filter(|t| t.queries[i].error.is_some())
            .collect();
        if let Some(first) = failed.first() {
            notes.push(format!(
                "{} failed under {} of the orderings and counts as reading the whole table there; first under ORDER BY {}: {}",
                query.label,
                failed.len(),
                render_key(&first.key),
                first.queries[i].error.as_deref().unwrap_or("")
            ));
        }
    }
    Ok(Outcome {
        run: RunInfo {
            chordin: env!("CARGO_PKG_VERSION").to_string(),
            clickhouse,
            started_at,
            schema: opts.schema.display().to_string(),
            data: opts.data.display().to_string(),
            queries: opts.queries.display().to_string(),
            columns: opts.columns.clone(),
            depth: opts.depth,
            max_trials: opts.max_trials,
            runs: opts.runs,
            table_rows: opts.table_rows,
            granule_rows,
        },
        table,
        queries,
        trials,
        current,
        total_rows,
        notes,
        seconds: started.elapsed().as_secs_f64(),
        work_dir: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_time() {
        assert_eq!(time_left(2.0), "about 5 s left");
        assert_eq!(time_left(17.0), "about 15 s left");
        assert_eq!(time_left(56.0), "about 55 s left");
        assert_eq!(time_left(58.0), "about 1 min left");
        assert_eq!(time_left(400.0), "about 7 min left");
    }

    #[test]
    fn timestamps() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
