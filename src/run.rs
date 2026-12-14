//! The search itself: which orderings get tried, in which order, and what is kept.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::local::Local;
use crate::report::{self, pct, score};
use crate::schema::{render_key, Table};
use crate::search;
use crate::sql;
use crate::trial::{Bench, QueryMetric, Trial};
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
    /// Where the directory of the run is created. None: the system temp directory.
    pub work_dir: Option<PathBuf>,
    /// Leave the directory of the run in place.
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

#[derive(Clone)]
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
    /// Present when the best ordering left a query to a projection: see [`ProjectionCheck`].
    pub projection_check: Option<ProjectionCheck>,
}

/// The table under the best ordering, built once more with the projections the report
/// would propose, and what the queries read on it. A projection is only proposed when
/// ClickHouse read its query from it here.
#[derive(Debug, Clone)]
pub struct ProjectionCheck {
    /// The sort order of each projection in that table.
    pub projections: Vec<Vec<String>>,
    /// `key` is the best ordering.
    pub trial: Trial,
}

/// A single-column key counts as pruning when some query reads at most this share of what
/// it reads with no key at all.
const PRUNES_BELOW: f64 = 0.9;

/// From this multiple of the table's rows on, a share prints as 101% or more.
const PRINTS_ABOVE_ALL: f64 = 1.005;

pub fn try_orderings(opts: &TryOptions) -> Result<Outcome> {
    let started = Instant::now();
    let parent = match &opts.work_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("could not create {}", dir.display()))?;
            dir.clone()
        }
        None => std::env::temp_dir(),
    };
    let work = fresh_dir(&parent)?;
    let mut result = explore(opts, &work, started);
    if !opts.keep {
        let _ = std::fs::remove_dir_all(&work);
    } else if let Ok(outcome) = &mut result {
        outcome.work_dir = Some(work);
    } else {
        eprintln!("work directory left in place: {}", work.display());
    }
    result
}

/// Makes the directory of this run inside `parent`: a new one, for this user only.
///
/// Everything chordin writes, and everything it deletes, is inside it. Creating it fails
/// when the name is taken, by a link as much as by a directory, so a run never works in a
/// place somebody else prepared and never touches files that were there before.
pub(crate) fn fresh_dir(parent: &Path) -> Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..16 {
        let name = format!(
            "chordin-{}-{:012x}",
            std::process::id(),
            (stamp + attempt) & 0xffff_ffff_ffff
        );
        let dir = parent.join(name);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not create a work directory in {}", parent.display())
                })
            }
        }
    }
    bail!("could not create a work directory in {}", parent.display())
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
        let message = &sql::printable(message);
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
        let mut line = sql::printable(&line).replace('\n', " ");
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
                sql::printable(&render_key(&trial.key))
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

/// Whether the query read clearly fewer rows than the granules its index selected hold:
/// it stopped before the end, as a query does once its LIMIT is full. Nothing is said
/// about a query whose selected rows are not known.
fn stopped_early(metric: &QueryMetric) -> bool {
    metric.error.is_none()
        && metric
            .selected_rows
            .is_some_and(|selected| (metric.read_rows as f64) < 0.9 * selected as f64)
}

/// How many times the rows of the data file the table has, as a whole number or with one
/// decimal below ten: `10`, `2.5`.
fn factor_of(table_rows: u64, sample_rows: u64) -> String {
    let ratio = table_rows as f64 / sample_rows.max(1) as f64;
    if ratio >= 9.95 {
        format!("{:.0}", ratio)
    } else {
        format!("{:.1}", ratio)
    }
}

/// What a sample leaves open about the queries that stop at their LIMIT: one note for those
/// that stop under today's ordering, one for those that stop under the best ordering. A
/// query that stops under both is in both notes, and nothing is said about which of its two
/// figures is further off.
///
/// Such a query can read a number of rows rather than a share of them: about as many from a
/// sample as from the table. Smaller granules do not correct that, and its share of the
/// sample is then too large, by up to the sampling ratio. Not every such query does, and
/// the data file does not tell which, so the figures stay as measured and the notes say
/// which way they can be off.
fn limit_notes(outcome: &Outcome, table_rows: u64) -> Vec<String> {
    let (queries, trials, total_rows) = (&outcome.queries, &outcome.trials, outcome.total_rows);
    let factor = factor_of(table_rows, total_rows);
    // A data file with nearly all the rows of the table: nothing to warn about.
    if table_rows <= total_rows || factor == "1.0" {
        return Vec::new();
    }
    let today = trials.iter().position(|t| t.key == outcome.current);
    let best = report::ranking(outcome).first().copied();
    // The selected rows are known only for a query that can stop at a LIMIT.
    let stops = |trial: Option<usize>, query: usize| {
        trial.is_some_and(|t| stopped_early(&trials[t].queries[query]))
    };
    let under_today: Vec<usize> = (0..queries.len()).filter(|&i| stops(today, i)).collect();
    let under_best: Vec<usize> = (0..queries.len())
        .filter(|&i| best != today && stops(best, i))
        .collect();
    let names = |indexes: &[usize]| {
        let labels: Vec<&str> = indexes.iter().map(|&i| queries[i].label.as_str()).collect();
        report::and_list(&labels)
    };
    // The sentences the two notes share. `ordering` and `place` both name the ordering the
    // queries stop under: the first as the report calls it, the second after "of the table".
    let opening = |indexes: &[usize], ordering: &str, place: &str| {
        let one = indexes.len() == 1;
        format!(
            "{} {} at {} LIMIT under {}, before reading all the rows the index selected. The data file does not tell how many rows such a query reads from the table. If it reads about as many as from the data file, its share of the table {} is lower than the one shown, by up to {}× (the table has that many times the rows of the data file)",
            names(indexes),
            if one { "stops" } else { "stop" },
            if one { "its" } else { "their" },
            ordering,
            place,
            factor,
        )
    };

    let mut notes = Vec::new();
    if !under_today.is_empty() {
        let mut note = opening(&under_today, "today's ordering", "today");
        if let (Some(today), Some(best)) = (today, best) {
            if today != best {
                note.push_str(", and the best ordering looks better for it than it is");
                // What the two orderings read when these queries are left out.
                let others = |trial: usize| {
                    report::score_over(&trials[trial], queries, total_rows, |i| {
                        !under_today.contains(&i)
                    })
                };
                if let (Some(now), Some(then)) = (others(today), others(best)) {
                    // One query has no average.
                    let (subject, of_the_table) = if queries.len() - under_today.len() == 1 {
                        ("The other query reads", "of the table")
                    } else {
                        ("The other queries read", "of the table on average")
                    };
                    note.push_str(&format!(
                        ". {} {} {} today and {} under the best ordering",
                        subject,
                        report::pct(now),
                        of_the_table,
                        report::pct(then)
                    ));
                }
            }
        }
        notes.push(note);
    }
    if !under_best.is_empty() {
        notes.push(format!(
            "{}, and the best ordering looks worse for it than it is",
            opening(&under_best, "the best ordering", "under the best ordering")
        ));
    }
    notes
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
        // Statements that were there and were left out say why nothing remains.
        let left_out = match notes.as_slice() {
            [] => String::new(),
            [only] => format!(": {}", only),
            [first, rest @ ..] => format!(": {} (and {} more)", first, rest.len()),
        };
        bail!(
            "no SELECT statement to measure in {}{}",
            opts.queries.display(),
            left_out
        );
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
    notes.extend(bench.data_notes().iter().cloned());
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
                "the {} key columns can be ordered in {} ways, more than --max-trials {}; \
                 pass --max-trials {} to try them all",
                n,
                total,
                opts.max_trials,
                total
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
            let mentioned = |name: &str| queries.iter().any(|q| sql::mentions(&q.sql, name));
            // An ALIAS column cannot be in a key. A filter on it is a filter on the columns
            // it is computed from, so those are candidates when a query names the alias.
            // An alias can be computed from another alias; the names found so far are
            // followed until no new one turns up.
            let mut named: Vec<&str> = table
                .columns
                .iter()
                .filter(|c| mentioned(&c.name))
                .map(|c| c.name.as_str())
                .collect();
            let mut next = 0;
            while next < named.len() {
                let column = table.columns.iter().find(|c| c.name == named[next]);
                next += 1;
                let Some(alias) = column.filter(|c| c.default_kind == "ALIAS") else {
                    continue;
                };
                for other in &table.columns {
                    if !named.contains(&other.name.as_str())
                        && sql::mentions(&alias.default_expression, &other.name)
                    {
                        named.push(&other.name);
                    }
                }
            }
            let mut atoms: Vec<String> = table
                .columns
                .iter()
                .filter(|c| {
                    c.can_be_key(table.allows_nullable_key()) && named.contains(&c.name.as_str())
                })
                // Quoted where the name needs it: `a-b` unquoted would sort by a minus b.
                .map(|c| sql::display_ident(&c.name))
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
                "not combined further, none of them alone makes a query read a tenth less than with no key: {}",
                no_gain.join(", ")
            ));
        }

        // For each candidate that is an expression, the columns it is computed from.
        let sources: Vec<(String, Vec<String>)> = useful
            .iter()
            .filter(|atom| {
                !table
                    .columns
                    .iter()
                    .any(|c| &sql::display_ident(&c.name) == *atom)
            })
            .map(|atom| {
                let columns = table
                    .columns
                    .iter()
                    .filter(|c| sql::mentions(atom, &c.name))
                    .map(|c| sql::display_ident(&c.name))
                    .collect();
                (atom.clone(), columns)
            })
            .collect();

        let wanted = opts.depth.min(useful.len());
        let everything = search::count_range(useful.len(), 2, wanted);
        if wanted >= 2 && everything <= opts.max_trials {
            let mut keys = Vec::new();
            for len in 2..=wanted {
                keys.extend(search::permutations(&useful, len));
            }
            keys.retain(|key| !search::has_idle_expression(key, &sources));
            runner.say(&format!(
                "{} orderings of 2 to {} of: {}",
                keys.len(),
                wanted,
                useful.join(", ")
            ));
            for (i, key) in keys.iter().enumerate() {
                runner.run(
                    key,
                    &format!("{}/{}", i + 1, keys.len()),
                    keys.len() - i - 1,
                )?;
            }
        } else if wanted >= 2 {
            // Too many orderings to try them all. A key prunes by its leading columns
            // first, so the orderings of each length are grown from the best ones that are
            // one column shorter, as many of them as the budget allows.
            let mut shorter: Vec<usize> = Vec::new();
            for column in &useful {
                shorter.push(runner.run(std::slice::from_ref(column), "", 0)?);
            }
            let mut used: u64 = 0;
            let mut steps: Vec<String> = Vec::new();
            for len in 2..=wanted {
                let share = opts.max_trials.saturating_sub(used) / (wanted - len + 1) as u64;
                let per_ordering = (useful.len() - (len - 1)) as u64;
                let width = ((share / per_ordering) as usize).min(shorter.len());
                if width == 0 {
                    break;
                }
                let share_of =
                    |t: usize| score(&runner.trials[t], runner.bench.queries(), runner.total_rows);
                shorter.sort_by(|&a, &b| {
                    share_of(a).total_cmp(&share_of(b)).then(
                        runner.trials[a]
                            .bytes_on_disk
                            .cmp(&runner.trials[b].bytes_on_disk),
                    )
                });
                shorter.truncate(width);
                let mut keys: Vec<Vec<String>> = Vec::new();
                for &t in &shorter {
                    for column in &useful {
                        if !runner.trials[t].key.contains(column) {
                            let mut key = runner.trials[t].key.clone();
                            key.push(column.clone());
                            if !search::has_idle_expression(&key, &sources) {
                                keys.push(key);
                            }
                        }
                    }
                }
                runner.say(&format!(
                    "{} orderings of {} columns, grown from the best {} of {}",
                    keys.len(),
                    len,
                    width,
                    len - 1
                ));
                steps.push(format!(
                    "the best {} of {} {} gave {} of {}",
                    width,
                    len - 1,
                    if len == 2 { "column" } else { "columns" },
                    keys.len(),
                    len
                ));
                used += keys.len() as u64;
                let mut grown = Vec::with_capacity(keys.len());
                for (i, key) in keys.iter().enumerate() {
                    grown.push(runner.run(
                        key,
                        &format!("{}/{}", i + 1, keys.len()),
                        keys.len() - i - 1,
                    )?);
                }
                shorter = grown;
            }
            notes.push(format!(
                "{} columns give {} orderings of 2 to {} columns, more than --max-trials {}; instead of all of them, each length was grown from the best orderings one column shorter: {}",
                useful.len(),
                everything,
                wanted,
                opts.max_trials,
                if steps.is_empty() {
                    "the budget did not reach two columns".to_string()
                } else {
                    steps.join(", ")
                }
            ));
        }
    }
    let mut outcome = Outcome {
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
        table: table.clone(),
        queries: runner.bench.queries().to_vec(),
        trials: std::mem::take(&mut runner.trials),
        current,
        total_rows: runner.total_rows,
        notes: Vec::new(),
        seconds: 0.0,
        work_dir: None,
        projection_check: None,
    };
    if !table.fixed_key_set() {
        outcome.projection_check = check_projections(&mut runner, &outcome, &mut notes)?;
    }
    runner.close();
    drop(runner);
    let (queries, trials, total_rows) = (&outcome.queries, &outcome.trials, outcome.total_rows);
    // ClickHouse counts a row each time a query reads it, so a share can go above 100%.
    // The note names the queries whose share prints as 101% or more somewhere.
    let more_than_once: Vec<&str> = queries
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            trials
                .iter()
                .any(|t| t.queries[*i].read_rows as f64 > total_rows as f64 * PRINTS_ABOVE_ALL)
        })
        .map(|(_, q)| q.label.as_str())
        .collect();
    if !more_than_once.is_empty() {
        let one = more_than_once.len() == 1;
        notes.push(format!(
            "{} {} some rows more than once (several subqueries over the table, a self-join, or a second read for the rows a LIMIT keeps) and each read counts, so {} share of the table's rows can be above 100%",
            more_than_once.join(", "),
            if one { "reads" } else { "read" },
            if one { "its" } else { "their" },
        ));
    }
    if let Some(table_rows) = opts.table_rows {
        notes.extend(limit_notes(&outcome, table_rows));
    }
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
    outcome.notes = notes;
    outcome.seconds = started.elapsed().as_secs_f64();
    Ok(outcome)
}

/// Builds the table under the best ordering once more with the projections the report is
/// about to propose, and measures the queries on it.
///
/// What a query reads under another ordering does not say what it reads from a projection
/// in that ordering: ClickHouse has to choose the projection, and it does not always. A
/// projection it did not read the query from is dropped with a note, and the table is built
/// again with the ones that are left, so that the figures in the report are those of the
/// table the report describes.
fn check_projections(
    runner: &mut Runner,
    outcome: &Outcome,
    notes: &mut Vec<String>,
) -> Result<Option<ProjectionCheck>> {
    let analysis = report::analyze(outcome)?;
    if analysis.hints.is_empty() {
        return Ok(None);
    }
    let best = outcome.trials[analysis.best].key.clone();
    let mut wanted: Vec<Vec<String>> = Vec::new();
    for hint in &analysis.hints {
        if !wanted.contains(&hint.better_order_by) {
            wanted.push(hint.better_order_by.clone());
        }
    }
    let mut reported: Vec<&str> = Vec::new();
    for round in 0..2 {
        let names: Vec<String> = wanted.iter().map(|order| render_key(order)).collect();
        let noun = if wanted.len() == 1 {
            "projection"
        } else {
            "projections"
        };
        runner.say(&format!(
            "checking the {} sorted by {} on a table ordered by {}",
            noun,
            names.join(" and "),
            render_key(&best)
        ));
        let trial = match runner.bench.run_with_projections(&best, &wanted) {
            Ok(trial) => trial,
            Err(error) => {
                notes.push(format!(
                    "the table with the proposed {} could not be built, so the figures for {} are put together from separate trials: {}",
                    noun,
                    if wanted.len() == 1 { "it" } else { "them" },
                    first_line(&format!("{:#}", error))
                ));
                return Ok(None);
            }
        };
        if runner.progress == Progress::Lines {
            eprintln!(
                "  {:>9}  read {:>6}  {:>5.1}s  ORDER BY {} with {}",
                "check",
                pct(score(&trial, &outcome.queries, outcome.total_rows)),
                trial.seconds,
                sql::printable(&render_key(&best)),
                sql::printable(&names.join(", "))
            );
        }
        let check = ProjectionCheck {
            projections: wanted.clone(),
            trial,
        };
        let mut used: Vec<Vec<String>> = Vec::new();
        for hint in &analysis.hints {
            if !wanted.contains(&hint.better_order_by) {
                continue;
            }
            match report::read_with_projection(outcome, &check, hint) {
                Some(_) => {
                    if !used.contains(&hint.better_order_by) {
                        used.push(hint.better_order_by.clone());
                    }
                }
                None if !reported.contains(&hint.query.as_str()) => {
                    reported.push(&hint.query);
                    let read = outcome
                        .queries
                        .iter()
                        .position(|q| q.label == hint.query)
                        .map(|i| check.trial.queries[i].charged_rows(outcome.total_rows))
                        .unwrap_or(outcome.total_rows);
                    notes.push(format!(
                        "{}: a projection sorted by {} was built for it on the table ordered by {}, and ClickHouse did not read the query from it ({} of the table with the projection in place), so it is not proposed",
                        hint.query,
                        render_key(&hint.better_order_by),
                        render_key(&best),
                        pct(read as f64 / outcome.total_rows as f64)
                    ));
                }
                None => {}
            }
        }
        if used.len() == wanted.len() || used.is_empty() || round == 1 {
            return Ok(Some(check));
        }
        wanted = used;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_query_that_stopped_at_its_limit() {
        let metric = |read_rows: u64, selected_rows: Option<u64>| QueryMetric {
            read_rows,
            read_bytes: 0,
            marks: 0,
            selected_rows,
            duration_ms: 0,
            error: None,
            projections: Vec::new(),
        };
        // The index selected the whole data file, and the query stopped after 36 granules.
        assert!(stopped_early(&metric(29_628, Some(200_855))));
        assert!(!stopped_early(&metric(200_855, Some(200_855))));
        // A query that reads the table twice read more than was selected.
        assert!(!stopped_early(&metric(4_938, Some(2_469))));
        // No LIMIT, or a statement EXPLAIN ESTIMATE did not take.
        assert!(!stopped_early(&metric(29_628, None)));
        let mut failed = metric(0, Some(200_855));
        failed.error = Some("failed".to_string());
        assert!(!stopped_early(&failed));

        assert_eq!(factor_of(2_000_000, 200_855), "10");
        assert_eq!(factor_of(12_525_825, 3_129_975), "4.0");
        assert_eq!(factor_of(1_000_000, 400_000), "2.5");
    }

    #[test]
    fn says_which_way_a_query_that_stops_at_its_limit_can_be_off() {
        use crate::report::tests::outcome;
        const QUERIES: [&str; 4] = [
            "SELECT * FROM d.t WHERE b = 1 LIMIT 5",
            "SELECT * FROM d.t WHERE b = 2 ORDER BY b LIMIT 5",
            "SELECT count() FROM d.t WHERE b = 3",
            "SELECT count() FROM d.t WHERE b = 4",
        ];
        const SHARED: &str = "before reading all the rows the index selected. The data file does not tell how many rows such a query reads from the table. If it reads about as many as from the data file, its share of the table";
        const SCALE: &str = "is lower than the one shown, by up to 10× (the table has that many times the rows of the data file)";
        let selected = |outcome: &mut Outcome, trial: usize, query: usize| {
            outcome.trials[trial].queries[query].selected_rows = Some(1000)
        };

        // A data file of 1,000 rows: what q1 to q4 read today (a) and under (b).
        let mut two = outcome(
            &QUERIES,
            &[
                (&["a"], &[100, 1000, 1000, 600], 10),
                (&["b"], &[50, 40, 100, 20], 10),
            ],
        );
        two.queries[2].weight = 2.0;
        // q1 stops under both orderings, q2 only under the best one: under today's it read
        // all the rows the index selected. q3 and q4 have no LIMIT.
        selected(&mut two, 0, 0);
        selected(&mut two, 1, 0);
        selected(&mut two, 0, 1);
        selected(&mut two, 1, 1);
        // Without q1 the queries read (1000 + 2 x 1000 + 600) of 4 x 1,000 rows today and
        // (40 + 2 x 100 + 20) under (b).
        assert_eq!(
            limit_notes(&two, 10_000),
            [
                format!("q1 stops at its LIMIT under today's ordering, {SHARED} today {SCALE}, and the best ordering looks better for it than it is. The other queries read 90% of the table on average today and 6.5% under the best ordering"),
                format!("q1 and q2 stop at their LIMIT under the best ordering, {SHARED} under the best ordering {SCALE}, and the best ordering looks worse for it than it is"),
            ]
        );
        // The data file has all the rows of the table, or nearly all.
        assert!(limit_notes(&two, 1000).is_empty());
        assert!(limit_notes(&two, 1040).is_empty());

        // Two queries stop under today's ordering only, and one other is left: it has no
        // average.
        let mut three = outcome(
            &QUERIES[..3],
            &[
                (&["a"], &[100, 200, 1000], 10),
                (&["b"], &[50, 40, 100], 10),
            ],
        );
        selected(&mut three, 0, 0);
        selected(&mut three, 0, 1);
        assert_eq!(
            limit_notes(&three, 2500),
            [format!("q1 and q2 stop at their LIMIT under today's ordering, {SHARED} today is lower than the one shown, by up to 2.5× (the table has that many times the rows of the data file), and the best ordering looks better for it than it is. The other query reads 100% of the table today and 10% under the best ordering")]
        );
        // Every query stops today: there is no other query to speak of.
        selected(&mut three, 0, 2);
        three.trials[0].queries[2].read_rows = 300;
        let notes = limit_notes(&three, 10_000);
        assert_eq!(notes.len(), 1, "{:?}", notes);
        assert!(
            notes[0].starts_with("q1, q2 and q3 stop at their LIMIT under today's ordering,")
                && notes[0].ends_with("the best ordering looks better for it than it is"),
            "{}",
            notes[0]
        );

        // No ordering reads less than today's: there is no best ordering to compare with.
        let mut alone = outcome(&QUERIES[..1], &[(&["a"], &[100], 10)]);
        selected(&mut alone, 0, 0);
        assert_eq!(
            limit_notes(&alone, 10_000),
            [format!(
                "q1 stops at its LIMIT under today's ordering, {SHARED} today {SCALE}"
            )]
        );
    }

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
