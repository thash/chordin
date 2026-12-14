//! Ranking the trials and working out what there is to say about them. The human report
//! (`text`) and the record (`record`) both print what [`analyze`] returns.

use anyhow::{anyhow, Result};
use serde::Serialize;

use crate::run::{Outcome, ProjectionCheck};
use crate::schema::{render_key, Table};
use crate::sql;
use crate::trial::Trial;
use crate::workload::Query;

/// Share of the table the workload reads under this ordering: rows read per query, weighted,
/// over the rows of the table. 0.03 means the average query reads 3% of the table.
pub fn score(trial: &Trial, queries: &[Query], total_rows: u64) -> f64 {
    let weights: f64 = queries.iter().map(|q| q.weight).sum();
    if weights <= 0.0 || total_rows == 0 {
        return 0.0;
    }
    let read: f64 = trial
        .queries
        .iter()
        .zip(queries)
        .map(|(metric, query)| query.weight * metric.charged_rows(total_rows) as f64)
        .sum();
    read / (weights * total_rows as f64)
}

/// [`score`] over the queries `keep` lets through, by their place in the workload. None when
/// there is nothing to average: no such query, or weights that add up to nothing.
pub fn score_over(
    trial: &Trial,
    queries: &[Query],
    total_rows: u64,
    keep: impl Fn(usize) -> bool,
) -> Option<f64> {
    let (mut read, mut weights) = (0.0, 0.0);
    for (i, (metric, query)) in trial.queries.iter().zip(queries).enumerate() {
        if keep(i) {
            read += query.weight * metric.charged_rows(total_rows) as f64;
            weights += query.weight;
        }
    }
    (weights > 0.0 && total_rows > 0).then(|| read / (weights * total_rows as f64))
}

pub fn scores(outcome: &Outcome) -> Vec<f64> {
    outcome
        .trials
        .iter()
        .map(|t| score(t, &outcome.queries, outcome.total_rows))
        .collect()
}

/// The share as the report prints it, in percent, with its number of decimals: whole
/// percents from 10% up, one decimal from 1%, two below.
fn printed(share: f64) -> (f64, usize) {
    let p = share * 100.0;
    let tenths = (p * 10.0).round() / 10.0;
    let hundredths = (p * 100.0).round() / 100.0;
    // The number of decimals follows the rounded value, so that 9.97 prints as 10% and
    // not as 10.0%.
    if tenths >= 10.0 {
        (p.round(), 0)
    } else if hundredths >= 1.0 {
        (tenths, 1)
    } else {
        (hundredths, 2)
    }
}

/// The figure two orderings are compared by: the share as printed. An ordering that reads
/// nothing prints 0% and one that reads next to nothing prints <0.01%, and those two are
/// not the same figure.
fn figure(share: f64) -> f64 {
    let value = printed(share).0;
    if value == 0.0 && share > 0.0 {
        f64::MIN_POSITIVE
    } else {
        value
    }
}

/// Trial indexes from best to worst. Orderings whose share prints the same are a tie. The
/// ordering the table has today wins a tie, because a table is not worth building again
/// for the same share. Among the others the shorter key goes first, then the smaller table
/// on disk.
pub fn ranking(outcome: &Outcome) -> Vec<usize> {
    let scores = scores(outcome);
    let mut order: Vec<usize> = (0..outcome.trials.len()).collect();
    order.sort_by(|&a, &b| {
        let (left, right) = (&outcome.trials[a], &outcome.trials[b]);
        let other = |trial: &Trial| trial.key != outcome.current;
        figure(scores[a])
            .total_cmp(&figure(scores[b]))
            .then(other(left).cmp(&other(right)))
            .then(left.key.len().cmp(&right.key.len()))
            .then(left.bytes_on_disk.cmp(&right.bytes_on_disk))
            .then(scores[a].total_cmp(&scores[b]))
    });
    order
}

/// True when a shorter ordering that this one extends reads no more, as printed: the extra
/// key columns bought nothing.
fn adds_nothing(outcome: &Outcome, scores: &[f64], index: usize) -> bool {
    let key = &outcome.trials[index].key;
    outcome.trials.iter().enumerate().any(|(other, trial)| {
        trial.key.len() < key.len()
            && key.starts_with(&trial.key)
            && figure(scores[other]) <= figure(scores[index])
    })
}

/// A query the best ordering leaves expensive although another ordering serves it well:
/// the place where a projection could help.
#[derive(Debug, Clone, Serialize)]
pub struct Hint {
    pub query: String,
    pub read_share_under_best: f64,
    pub better_order_by: Vec<String>,
    pub read_share_under_better: f64,
    /// Size of the trial table sorted by `better_order_by`: about what a projection in
    /// that order adds to the table.
    pub better_bytes_on_disk: u64,
    /// What the query read on the table that was built with the projection, when one was.
    pub read_share_with_projection: Option<f64>,
}

/// A query qualifies when the best ordering still reads at least this share of the table...
const EXPENSIVE_FROM: f64 = 0.5;
/// ...and some other ordering reads at most this fraction of that.
const MUCH_BETTER: f64 = 0.25;
/// An ordering reading up to this multiple of the least read counts as just as good.
const CLOSE_TO_LEAST: f64 = 1.1;
/// Below this ratio two readings count as the same.
pub const NOTICEABLE: f64 = 1.05;

pub fn hints(outcome: &Outcome, order: &[usize]) -> Vec<Hint> {
    let Some(&best) = order.first() else {
        return Vec::new();
    };
    let total = outcome.total_rows as f64;
    let mut out = Vec::new();
    for (i, query) in outcome.queries.iter().enumerate() {
        let read = |t: usize| outcome.trials[t].queries[i].charged_rows(outcome.total_rows);
        let under_best = read(best) as f64 / total;
        if under_best < EXPENSIVE_FROM {
            continue;
        }
        // ClickHouse picks a projection when its index selects fewer granules. An ordering
        // under which the query reads little because it reads in key order and a LIMIT
        // stops it early selects as many granules as before, and its projection would
        // go unused: only orderings whose index does the work count here.
        let marks = |t: usize| outcome.trials[t].queries[i].marks as f64;
        let by_index: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&t| marks(t) <= marks(best) * MUCH_BETTER)
            .collect();
        let Some(least) = by_index.iter().map(|&t| read(t)).min() else {
            continue;
        };
        // The shortest key that comes close to the least any of them reads for this query;
        // among keys of the same length, the one that ranks better overall.
        let close = least as f64 * CLOSE_TO_LEAST;
        let alone = by_index
            .iter()
            .copied()
            .filter(|&t| (read(t) as f64) <= close)
            .min_by_key(|&t| outcome.trials[t].key.len());
        let Some(alone) = alone else { continue };
        let under_alone = read(alone) as f64 / total;
        if under_alone <= under_best * MUCH_BETTER {
            out.push(Hint {
                query: query.label.clone(),
                read_share_under_best: under_best,
                better_order_by: outcome.trials[alone].key.clone(),
                read_share_under_better: under_alone,
                better_bytes_on_disk: outcome.trials[alone].bytes_on_disk,
                read_share_with_projection: None,
            });
        }
    }
    out
}

/// The share of the table the query of `hint` read on the table built with its projection.
/// None when that table has no such projection, or when the query still reads more than
/// [`MUCH_BETTER`] of what it reads under the best ordering: ClickHouse did not take the
/// projection for it.
pub fn read_with_projection(
    outcome: &Outcome,
    check: &ProjectionCheck,
    hint: &Hint,
) -> Option<f64> {
    if !check.projections.contains(&hint.better_order_by) {
        return None;
    }
    let query = outcome.queries.iter().position(|q| q.label == hint.query)?;
    let metric = check.trial.queries.get(query)?;
    let share = metric.charged_rows(outcome.total_rows) as f64 / outcome.total_rows as f64;
    (share <= hint.read_share_under_best * MUCH_BETTER).then_some(share)
}

/// 0.0312 -> "3.1%".
pub fn pct(share: f64) -> String {
    let (value, decimals) = printed(share);
    if value == 0.0 {
        let text = if share > 0.0 { "<0.01%" } else { "0%" };
        return text.to_string();
    }
    format!("{:.*}%", decimals, value)
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

pub fn human_seconds(seconds: f64) -> String {
    if seconds >= 60.0 {
        format!(
            "{}m{:02}s",
            (seconds / 60.0) as u64,
            (seconds % 60.0) as u64
        )
    } else {
        format!("{:.1}s", seconds)
    }
}

pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What a query is called in the tables: its WHERE clause, the WHERE clause of its first
/// subquery when it has none of its own, or else its beginning.
pub(crate) fn query_label(sql: &str) -> String {
    const LONGEST: usize = 200;
    let label = sql::filter_clause(sql)
        .or_else(|| sql::subquery_filter_clause(sql).map(|inner| format!("(… {})", inner)))
        .unwrap_or_else(|| sql::squeeze(sql));
    if label.chars().count() > LONGEST {
        let cut: String = label.chars().take(LONGEST - 1).collect();
        format!("{}…", cut)
    } else {
        label
    }
}

/// One query, today and under the best ordering.
#[derive(Debug, Clone)]
pub struct QueryChange {
    pub label: String,
    /// See [`query_label`].
    pub filter: String,
    pub weight: f64,
    /// Rows read under the ordering the table has today.
    pub current_rows: u64,
    /// Rows read under the best ordering (the whole table when the query fails there).
    pub best_rows: u64,
    pub fails_under_best: bool,
    /// The least any ordering reads for this query, and the first ordering that does.
    pub least_rows: u64,
    pub least_order_by: Vec<String>,
    /// The projections of the table ClickHouse reads the query from under the best
    /// ordering. Empty when it reads the table itself.
    pub best_projections: Vec<String>,
}

/// A query that reads no more rows under the best ordering than under today's and still
/// took much longer in its trial. The rows read do not show what a query gets from rows
/// that already lie in the order it needs: a sort or a window that follows today's key
/// has to sort under another one.
#[derive(Debug, Clone, Serialize)]
pub struct Slower {
    pub query: String,
    /// Time of the query in the trial under today's ordering, and under the best one.
    pub current_ms: u64,
    pub best_ms: u64,
}

/// A query counts as slower when it took at least this many times as long...
const SLOWER_BY: f64 = 2.0;
/// ...and at least this many milliseconds longer. A busy machine adds less than this to
/// one run of a query.
const SLOWER_MS: u64 = 100;

/// Everything the reports say about a run, worked out once.
#[derive(Debug, Clone)]
pub struct Analysis {
    /// Trial indexes from best to worst.
    pub order: Vec<usize>,
    /// Read share per trial, by trial index.
    pub scores: Vec<f64>,
    /// By trial index: false for an ordering that reads no less than a shorter one it
    /// extends. The current ordering and the keyless table are always listed.
    pub listed: Vec<bool>,
    pub best: usize,
    pub current: usize,
    pub no_key: Option<usize>,
    pub queries: Vec<QueryChange>,
    pub hints: Vec<Hint>,
    /// The read share under the best ordering with the projections of `hints` in place.
    /// Measured when the run built that table (`projections_measured`). Otherwise put
    /// together from separate trials: every query with a projection candidate is taken to
    /// read what it reads under that candidate's ordering.
    pub with_projections: Option<f64>,
    pub projections_measured: bool,
    /// Size of the table with the projections, when it was built.
    pub bytes_with_projections: Option<u64>,
    /// Indexes of the queries no ordering changes: the most any ordering tried reads is
    /// within [`NOTICEABLE`] of the least. A query without a filter is one, and so is a
    /// query ClickHouse answers from the statistics it keeps for every part.
    pub unaffected: Vec<usize>,
    /// The read share over the other queries, under the current and under the best
    /// ordering. None when no query is unaffected, or all of them are.
    pub rest_share: Option<(f64, f64)>,
    /// Queries the best ordering makes slower without making them read more: see [`Slower`].
    pub slower: Vec<Slower>,
}

impl Analysis {
    /// Position among the listed orderings, from 1: the number the report for people
    /// prints. None for an ordering that is not listed.
    pub fn rank(&self, trial: usize) -> Option<usize> {
        self.order
            .iter()
            .filter(|&&t| self.listed[t])
            .position(|&t| t == trial)
            .map(|at| at + 1)
    }
}

pub fn analyze(outcome: &Outcome) -> Result<Analysis> {
    let order = ranking(outcome);
    let best = *order
        .first()
        .ok_or_else(|| anyhow!("no ordering was tried"))?;
    let current = outcome
        .trials
        .iter()
        .position(|t| t.key == outcome.current)
        .ok_or_else(|| {
            anyhow!(
                "no trial for the current ORDER BY {}",
                render_key(&outcome.current)
            )
        })?;
    let no_key = outcome.trials.iter().position(|t| t.key.is_empty());
    let scores = scores(outcome);
    let listed = (0..outcome.trials.len())
        .map(|t| t == current || Some(t) == no_key || !adds_nothing(outcome, &scores, t))
        .collect();

    let total = outcome.total_rows;
    let queries: Vec<QueryChange> = outcome
        .queries
        .iter()
        .enumerate()
        .map(|(i, query)| {
            let read = |t: usize| outcome.trials[t].queries[i].charged_rows(total);
            let least = order
                .iter()
                .copied()
                .min_by_key(|&t| read(t))
                .unwrap_or(best);
            QueryChange {
                label: query.label.clone(),
                filter: query_label(&query.sql),
                weight: query.weight,
                current_rows: read(current),
                best_rows: read(best),
                fails_under_best: outcome.trials[best].queries[i].error.is_some(),
                least_rows: read(least),
                least_order_by: outcome.trials[least].key.clone(),
                best_projections: outcome.trials[best].queries[i].projections.clone(),
            }
        })
        .collect();

    let candidates = hints(outcome, &order);
    // With a table that has the projections, only those ClickHouse took are proposed, and
    // the figures are the ones measured on it.
    let check = outcome.projection_check.as_ref();
    let hints: Vec<Hint> = match check {
        None => candidates,
        Some(check) => candidates
            .into_iter()
            .filter_map(|mut hint| {
                let share = read_with_projection(outcome, check, &hint)?;
                hint.read_share_with_projection = Some(share);
                Some(hint)
            })
            .collect(),
    };
    let measured = check.filter(|_| !hints.is_empty());
    let with_projections = (!hints.is_empty() && total > 0).then(|| match measured {
        Some(check) => score(&check.trial, &outcome.queries, total),
        None => {
            let weights: f64 = queries.iter().map(|q| q.weight).sum();
            let read: f64 = queries
                .iter()
                .map(|q| {
                    let share = hints
                        .iter()
                        .find(|h| h.query == q.label)
                        .map(|h| h.read_share_under_better)
                        .unwrap_or(q.best_rows as f64 / total as f64);
                    q.weight * share
                })
                .sum();
            read / weights
        }
    });

    let unaffected: Vec<usize> = if outcome.trials.len() < 2 {
        Vec::new()
    } else {
        (0..queries.len())
            .filter(|&i| {
                let rows = outcome
                    .trials
                    .iter()
                    .map(|t| t.queries[i].charged_rows(total));
                let least = rows.clone().min().unwrap_or(0);
                let most = rows.max().unwrap_or(0);
                most as f64 <= least as f64 * NOTICEABLE
            })
            .collect()
    };
    let rest_share = (!unaffected.is_empty() && unaffected.len() < queries.len() && total > 0)
        .then(|| {
            let share = |rows: fn(&QueryChange) -> u64| {
                let (mut read, mut weights) = (0.0, 0.0);
                for (i, query) in queries.iter().enumerate() {
                    if !unaffected.contains(&i) {
                        read += query.weight * rows(query) as f64;
                        weights += query.weight;
                    }
                }
                read / (weights * total as f64)
            };
            (share(|q| q.current_rows), share(|q| q.best_rows))
        });

    // The times are one machine's, so they only point at what to time on the real table.
    // A query that reads more is left out: the report shows that already.
    let slower: Vec<Slower> = outcome
        .queries
        .iter()
        .enumerate()
        .filter_map(|(i, query)| {
            let (today, new) = (
                &outcome.trials[current].queries[i],
                &outcome.trials[best].queries[i],
            );
            let no_more_rows = new.read_rows as f64 <= today.read_rows as f64 * NOTICEABLE;
            let took_longer = new.duration_ms as f64 >= today.duration_ms as f64 * SLOWER_BY
                && new.duration_ms >= today.duration_ms + SLOWER_MS;
            (best != current
                && today.error.is_none()
                && new.error.is_none()
                && no_more_rows
                && took_longer)
                .then(|| Slower {
                    query: query.label.clone(),
                    current_ms: today.duration_ms,
                    best_ms: new.duration_ms,
                })
        })
        .collect();

    Ok(Analysis {
        order,
        scores,
        listed,
        best,
        current,
        no_key,
        queries,
        hints,
        with_projections,
        projections_measured: measured.is_some(),
        bytes_with_projections: measured.map(|check| check.trial.bytes_on_disk),
        unaffected,
        rest_share,
        slower,
    })
}

/// `q1–q4, q7, q30` for the queries at these indexes: runs of neighbours are joined.
pub fn label_ranges(queries: &[QueryChange], indexes: &[usize]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut at = 0;
    while at < indexes.len() {
        let mut end = at;
        while end + 1 < indexes.len() && indexes[end + 1] == indexes[end] + 1 {
            end += 1;
        }
        let (first, last) = (&queries[indexes[at]].label, &queries[indexes[end]].label);
        parts.push(match end - at {
            0 => first.clone(),
            1 => format!("{}, {}", first, last),
            _ => format!("{}–{}", first, last),
        });
        at = end + 1;
    }
    parts.join(", ")
}

/// How many times less (above 1) or more (below 1) `after` is than `before`. None when the
/// two cannot be compared: nothing was read before, or nothing is read after.
pub fn times_less(before: f64, after: f64) -> Option<f64> {
    (before > 0.0 && after > 0.0).then(|| before / after)
}

/// 7.66 -> "7.7", 89.6 -> "90", 1260.4 -> "1,260".
pub fn factor(times: f64) -> String {
    if times < 9.95 {
        format!("{:.1}", times)
    } else {
        thousands(times.round() as u64)
    }
}

/// `db.table`, quoted only where it has to be.
pub fn table_name(table: &Table) -> String {
    format!(
        "{}.{}",
        sql::display_ident(&table.database),
        sql::display_ident(&table.name)
    )
}

/// `db.table_chordin`: the name the suggested statements give the rebuilt table.
pub fn copy_name(table: &Table) -> String {
    format!(
        "{}.{}",
        sql::display_ident(&table.database),
        sql::display_ident(&format!("{}_chordin", table.name))
    )
}

/// Statements that build the table again under another ORDER BY, next to the original.
/// `CREATE TABLE ... AS` copies the columns; the engine clauses are written out, since an
/// explicit ENGINE replaces them. The PRIMARY KEY of the table is an exception: the copy
/// would take it over and fail, because it is no prefix of the new ORDER BY. The statement
/// then names the new key as the PRIMARY KEY, which is what the trial table had.
pub fn copy_sql(table: &Table, key: &[String]) -> Vec<String> {
    let source = table_name(table);
    let target = copy_name(table);
    let mut engine = format!(
        "ENGINE = {}",
        sql::render_engine(&table.engine, &table.engine_args)
    );
    if !table.partition_key.is_empty() {
        engine.push_str(&format!(" PARTITION BY {}", table.partition_key));
    }
    if table.clauses.primary_key {
        engine.push_str(&format!(" PRIMARY KEY {}", render_key(key)));
    }
    engine.push_str(&format!(" ORDER BY {}", render_key(key)));
    // system.tables prints index_granularity even when it is the default.
    let settings: Vec<&str> = table
        .settings
        .iter()
        .map(|s| s.as_str())
        .filter(|s| *s != "index_granularity = 8192")
        .collect();
    if !settings.is_empty() {
        engine.push_str(&format!(" SETTINGS {}", settings.join(", ")));
    }
    vec![
        format!("CREATE TABLE {} AS {}\n{};", target, source, engine),
        format!("INSERT INTO {} SELECT * FROM {};", target, source),
    ]
}

/// What a person should know before running [`copy_sql`]: a paragraph for a SAMPLE BY the
/// new key does not satisfy, and one for the parts of the table the copy does not get.
pub fn copy_caveats(table: &Table, key: &[String]) -> Vec<String> {
    let mut caveats = Vec::new();
    let clauses = &table.clauses;
    // The same expression, however it is spaced.
    let compact = |expr: &str| -> String { expr.chars().filter(|c| !c.is_whitespace()).collect() };
    let sample_by = compact(&clauses.sample_by);
    if !sample_by.is_empty() && !key.iter().any(|k| compact(k) == sample_by) {
        caveats.push(format!(
            "The table has SAMPLE BY {}, which the copy takes over, and ClickHouse wants that expression in the key: add it at the end of the {}, or the CREATE TABLE fails.",
            clauses.sample_by.trim(),
            if clauses.primary_key {
                "PRIMARY KEY and of the ORDER BY"
            } else {
                "ORDER BY"
            }
        ));
    }
    let mut lacks: Vec<String> = Vec::new();
    if clauses.ttl {
        lacks.push("the TTL".to_string());
    }
    match clauses.settings.as_slice() {
        [] => {}
        [one] => lacks.push(format!("the setting {}", one)),
        names if names.len() <= 4 => lacks.push(format!("the settings {}", and_list(names))),
        names => lacks.push(format!("{} settings", names.len())),
    }
    if !clauses.replicated.is_empty() {
        lacks.push(format!("the replication ({})", clauses.replicated));
    }
    if !lacks.is_empty() {
        caveats.push(format!(
            "The copy is a table to time queries on: it leaves out {} of the table.",
            and_list(&lacks)
        ));
    }
    caveats
}

/// `a`, `a and b`, `a, b and c`.
pub fn and_list<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<&str> = items.iter().map(|s| s.as_ref()).collect();
    match items.as_slice() {
        [] => String::new(),
        [one] => one.to_string(),
        [first @ .., last] => format!("{} and {}", first.join(", "), last),
    }
}

/// `by_postcode1` for `(postcode1)`, `by_toyyyymm_date_town` for `(toYYYYMM(date), town)`.
///
/// The name keeps the ASCII letters and digits of the key. A key with anything else in it
/// that tells it from another key (`a-b` next to `a_b`, a column with a Japanese name) gets
/// four hex digits made from its text at the end, so that two projections of one table
/// never get the same name: `by_a_b_51f3`, `by_9c0e`.
pub fn projection_name(key: &[String]) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut lossy = false;
    for expr in key {
        let mut word = String::new();
        for c in expr.chars() {
            if c.is_ascii_alphanumeric() {
                word.push(c.to_ascii_lowercase());
                continue;
            }
            // Brackets, commas, blanks and quotes shape an expression; they do not name it.
            lossy |= !matches!(c, '_' | '(' | ')' | ',' | '`' | '"') && !c.is_whitespace();
            if !word.ends_with('_') && !word.is_empty() {
                word.push('_');
            }
        }
        let word = word.trim_end_matches('_');
        if !word.is_empty() {
            words.push(word.to_string());
        }
    }
    if lossy {
        words.push(key_digits(key));
    }
    format!("by_{}", words.join("_"))
}

/// Four hex digits made from the text of a key (FNV-1a): the same text gives the same
/// digits in every build.
fn key_digits(key: &[String]) -> String {
    let hash = key.join(", ").bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("{:04x}", hash & 0xffff)
}

/// One name for each of `keys`, for projections of one table: `projection_name`, and for
/// a key whose name is in use, that name with the digits of the key at its end. A name is
/// in use when another key before it has it, or when it is one of `taken`, the names of
/// the projections the table already has. `(a, b)` and `(a_b)` are both `by_a_b` on their
/// own, as are the columns `A` and `a`. The same key gets the same name wherever it stands
/// in the list.
pub fn projection_names(keys: &[&[String]], taken: &[&str]) -> Vec<String> {
    let mut given: Vec<(&[String], String)> = Vec::new();
    for key in keys {
        if given.iter().any(|(named, _)| named == key) {
            continue;
        }
        let in_use = |name: &str| {
            taken.iter().any(|t| t.eq_ignore_ascii_case(name))
                || given.iter().any(|(_, n)| n.eq_ignore_ascii_case(name))
        };
        let plain = projection_name(key);
        let mut name = plain.clone();
        if in_use(&name) {
            name = format!("{}_{}", plain, key_digits(key));
        }
        let mut number = 2;
        while in_use(&name) {
            name = format!("{}_{}", plain, number);
            number += 1;
        }
        given.push((key, name));
    }
    keys.iter()
        .filter_map(|key| given.iter().find(|(named, _)| named == key))
        .map(|(_, name)| name.clone())
        .collect()
}

/// The names of the projections the hints propose for `table`, one per hint. None of them
/// is the name of a projection the table has.
pub fn hint_names(hints: &[Hint], table: &Table) -> Vec<String> {
    let keys: Vec<&[String]> = hints.iter().map(|h| h.better_order_by.as_slice()).collect();
    projection_names(&keys, &table.projection_names())
}

/// Statements that add a projection called `name`, sorted by `key`, to the table named
/// `target`.
pub fn projection_sql(target: &str, name: &str, key: &[String]) -> Vec<String> {
    vec![
        format!(
            "ALTER TABLE {} ADD PROJECTION {} (SELECT * ORDER BY {});",
            target,
            name,
            key.join(", ")
        ),
        format!("ALTER TABLE {} MATERIALIZE PROJECTION {};", target, name),
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::run::RunInfo;
    use crate::trial::QueryMetric;

    #[test]
    fn formats() {
        assert_eq!(pct(1.0), "100%");
        assert_eq!(pct(0.42), "42%");
        assert_eq!(pct(0.0312), "3.1%");
        assert_eq!(pct(0.0041), "0.41%");
        assert_eq!(pct(0.00001), "<0.01%");
        assert_eq!(pct(0.0), "0%");
        assert_eq!(pct(0.0997), "10%");
        assert_eq!(pct(0.00997), "1.0%");
        assert_eq!(pct(1.0034), "100%");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(14_029_266), "13.4 MiB");
        assert_eq!(thousands(3_412_345), "3,412,345");
        assert_eq!(thousands(999), "999");
        assert_eq!(human_seconds(252.0), "4m12s");
        assert_eq!(factor(7.66), "7.7");
        assert_eq!(factor(9.97), "10");
        assert_eq!(factor(1260.4), "1,260");
        assert_eq!(times_less(83.0, 27.0).map(factor).as_deref(), Some("3.1"));
        assert_eq!(times_less(0.0, 27.0), None);
    }

    /// A 1,000-row table `d.t` sorted by `a`. Each query is its SQL; each trial is
    /// (key, rows read per query, bytes on disk).
    pub(crate) fn outcome(queries: &[&str], trials: &[(&[&str], &[u64], u64)]) -> Outcome {
        Outcome {
            run: RunInfo {
                chordin: "0.0.0".to_string(),
                clickhouse: "ClickHouse local version 0".to_string(),
                started_at: "2026-01-01T00:00:00Z".to_string(),
                schema: "schema.sql".to_string(),
                data: "sample.parquet".to_string(),
                queries: "queries.sql".to_string(),
                columns: Vec::new(),
                depth: 3,
                max_trials: 400,
                runs: 1,
                table_rows: None,
                granule_rows: 8192,
            },
            table: Table {
                database: "d".to_string(),
                name: "t".to_string(),
                engine: "MergeTree".to_string(),
                engine_args: Vec::new(),
                partition_key: String::new(),
                sorting_key: vec!["a".to_string()],
                settings: Vec::new(),
                columns: Vec::new(),
                clauses: Default::default(),
                projections: Vec::new(),
                notes: Vec::new(),
            },
            queries: queries
                .iter()
                .enumerate()
                .map(|(i, sql)| Query {
                    label: format!("q{}", i + 1),
                    sql: sql.to_string(),
                    weight: 1.0,
                })
                .collect(),
            trials: trials
                .iter()
                .map(|(key, read_rows, bytes_on_disk)| Trial {
                    key: key.iter().map(|k| k.to_string()).collect(),
                    queries: read_rows
                        .iter()
                        .map(|rows| QueryMetric {
                            read_rows: *rows,
                            read_bytes: rows * 8,
                            marks: rows / 100,
                            selected_rows: None,
                            duration_ms: 1,
                            error: None,
                            projections: Vec::new(),
                        })
                        .collect(),
                    rows: 1000,
                    bytes_on_disk: *bytes_on_disk,
                    parts: 1,
                    seconds: 0.5,
                })
                .collect(),
            current: vec!["a".to_string()],
            total_rows: 1000,
            notes: Vec::new(),
            seconds: 2.0,
            work_dir: None,
            projection_check: None,
        }
    }

    const ONE_QUERY: [&str; 1] = ["SELECT count() FROM d.t WHERE b = 1"];

    #[test]
    fn ties_as_printed_go_to_today_then_the_shorter_key_then_the_smaller_table() {
        let outcome = outcome(
            &ONE_QUERY,
            &[
                (&["a"], &[500], 10),
                (&["a", "b"], &[499], 10),
                (&["b"], &[500], 5),
                (&[], &[1000], 10),
                (&["b", "a"], &[100], 10),
                (&["c"], &[500], 7),
            ],
        );
        // (b, a) reads least. (a), (b), (c) and (a, b) all print 50%: (a) is the ordering
        // of today, (b) is smaller on disk than (c), and (a, b) is longer than the three.
        assert_eq!(ranking(&outcome), [4, 0, 2, 5, 1, 3]);

        let a = analyze(&outcome).unwrap();
        assert_eq!((a.best, a.current, a.no_key), (4, 0, Some(3)));
        // (a, b) reads no less than (a), which it extends.
        assert_eq!(a.listed, [true, false, true, true, true, true]);
        assert_eq!((a.rank(4), a.rank(0), a.rank(1)), (Some(1), Some(2), None));
        assert_eq!(a.queries[0].filter, "WHERE b = 1");
        assert_eq!(
            (a.queries[0].current_rows, a.queries[0].best_rows),
            (500, 100)
        );
        // Under the best ordering the query reads 10%, so there is no projection candidate.
        assert!(a.hints.is_empty());
        assert_eq!(a.with_projections, None);
    }

    #[test]
    fn projection_names_tell_the_keys_apart() {
        let name =
            |key: &[&str]| projection_name(&key.iter().map(|k| k.to_string()).collect::<Vec<_>>());
        assert_eq!(name(&["postcode1"]), "by_postcode1");
        assert_eq!(name(&["toYYYYMM(date)", "town"]), "by_toyyyymm_date_town");
        assert_eq!(name(&["a_b"]), "by_a_b");
        // Keys that the letters and digits alone do not tell apart.
        let (dash, city, shop) = (name(&["`a-b`"]), name(&["`都市`"]), name(&["`店舗`"]));
        assert!(
            dash.starts_with("by_a_b_") && dash.len() == "by_a_b_".len() + 4,
            "{}",
            dash
        );
        assert!(
            city.starts_with("by_") && city.len() == "by_".len() + 4,
            "{}",
            city
        );
        assert_ne!(city, shop);
        assert_eq!(city, name(&["`都市`"]));
        assert!(city.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'));

        // Keys that come to the same name on their own get different ones in one table.
        let keys = |list: &[&[&str]]| -> Vec<Vec<String>> {
            list.iter()
                .map(|key| key.iter().map(|k| k.to_string()).collect())
                .collect()
        };
        let names = |list: &[&[&str]]| {
            let owned = keys(list);
            projection_names(&owned.iter().map(Vec::as_slice).collect::<Vec<_>>(), &[])
        };
        let got = names(&[&["a", "b"], &["a_b"], &["a", "b"], &["A_B"], &["c"]]);
        assert_eq!(got[0], "by_a_b");
        assert!(got[1].starts_with("by_a_b_") && got[1].len() == "by_a_b_".len() + 4);
        assert_eq!(got[2], got[0]);
        assert!(
            got[3].starts_with("by_a_b_") && got[3] != got[1],
            "{:?}",
            got
        );
        assert_eq!(got[4], "by_c");

        // A name the table already uses for a projection of its own is not given again.
        let owned = keys(&[&["user_id"], &["day"]]);
        let got = projection_names(
            &owned.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            &["By_User_Id", "other"],
        );
        assert!(
            got[0].starts_with("by_user_id_") && got[0].len() == "by_user_id_".len() + 4,
            "{:?}",
            got
        );
        assert_eq!(got[1], "by_day");
    }

    #[test]
    fn the_copy_deals_with_the_clauses_it_takes_over() {
        let mut table = outcome(&["SELECT 1 FROM d.t"], &[(&["a"], &[1], 1)]).table;
        let key = ["b".to_string(), "toDate(c)".to_string()];
        assert!(copy_caveats(&table, &key).is_empty());
        assert_eq!(
            copy_sql(&table, &key)[0],
            "CREATE TABLE d.t_chordin AS d.t\nENGINE = MergeTree ORDER BY (b, toDate(c));"
        );

        // A PRIMARY KEY clause would come along and not fit the new ORDER BY.
        table.clauses.primary_key = true;
        assert_eq!(
            copy_sql(&table, &key)[0],
            "CREATE TABLE d.t_chordin AS d.t\nENGINE = MergeTree PRIMARY KEY (b, toDate(c)) ORDER BY (b, toDate(c));"
        );
        assert!(copy_caveats(&table, &key).is_empty());

        // SAMPLE BY comes along too, and the key has to have its expression.
        table.clauses.sample_by = "cityHash64( a )".to_string();
        let caveats = copy_caveats(&table, &key);
        assert_eq!(caveats.len(), 1);
        assert!(
            caveats[0]
                .starts_with("The table has SAMPLE BY cityHash64( a ), which the copy takes over"),
            "{}",
            caveats[0]
        );
        let with_it = ["b".to_string(), "cityHash64(a)".to_string()];
        assert!(copy_caveats(&table, &with_it).is_empty());

        // What the copy does not get.
        table.clauses.sample_by.clear();
        table.clauses.ttl = true;
        assert_eq!(
            copy_caveats(&table, &key),
            ["The copy is a table to time queries on: it leaves out the TTL of the table."]
        );
        table.clauses.settings = vec![
            "ttl_only_drop_parts".to_string(),
            "storage_policy".to_string(),
        ];
        table.clauses.replicated = "ReplicatedMergeTree".to_string();
        assert_eq!(
            copy_caveats(&table, &key),
            ["The copy is a table to time queries on: it leaves out the TTL, the settings ttl_only_drop_parts and storage_policy and the replication (ReplicatedMergeTree) of the table."]
        );
        assert_eq!(and_list(&["a", "b", "c"]), "a, b and c");
    }

    #[test]
    fn today_is_the_best_when_nothing_prints_a_lower_share() {
        // No ordering makes the query read less, and the table without a key is the
        // shortest of them: the table stays as it is.
        let outcome = outcome(
            &ONE_QUERY,
            &[
                (&["a"], &[1000], 10),
                (&[], &[1000], 8),
                (&["b"], &[999], 9),
                (&["a", "b"], &[1000], 10),
            ],
        );
        assert_eq!(ranking(&outcome), [0, 1, 2, 3]);
        let a = analyze(&outcome).unwrap();
        assert_eq!((a.best, a.current), (0, 0));

        // Reading nothing prints 0%, reading one row of a million prints <0.01%: no tie.
        let mut large = self::outcome(&ONE_QUERY, &[(&["a"], &[1], 10), (&["b"], &[0], 10)]);
        large.total_rows = 1_000_000;
        assert_eq!((pct(1e-6).as_str(), pct(0.0).as_str()), ("<0.01%", "0%"));
        assert_eq!(ranking(&large), [1, 0]);
    }

    #[test]
    fn names_the_queries_that_take_longer_without_reading_more() {
        let mut outcome = outcome(
            &[
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT a, row_number() OVER (PARTITION BY a ORDER BY c) FROM d.t",
                "SELECT count() FROM d.t WHERE a = 1",
                "SELECT sum(c) FROM d.t",
            ],
            &[
                (&["a"], &[1000, 1000, 10, 1000], 10),
                (&["b"], &[10, 1000, 500, 1000], 10),
            ],
        );
        let times = |outcome: &mut Outcome, trial: usize, ms: [u64; 4]| {
            for (metric, ms) in outcome.trials[trial].queries.iter_mut().zip(ms) {
                metric.duration_ms = ms;
            }
        };
        // Under (b), q2 reads the same rows and takes four times as long. q3 takes longer
        // too, and reads more, which the report shows anyway. q4 is 60 ms slower: too
        // little to tell from one run.
        times(&mut outcome, 0, [120, 110, 2, 40]);
        times(&mut outcome, 1, [3, 450, 300, 100]);
        let a = analyze(&outcome).unwrap();
        assert_eq!(a.best, 1);
        assert_eq!(a.slower.len(), 1);
        assert_eq!(a.slower[0].query, "q2");
        assert_eq!((a.slower[0].current_ms, a.slower[0].best_ms), (110, 450));

        // Nothing to say when the table stays as it is.
        times(&mut outcome, 1, [3000, 450, 300, 100]);
        outcome.trials[1].queries[0].read_rows = 1000;
        let a = analyze(&outcome).unwrap();
        assert_eq!(a.best, a.current);
        assert!(a.slower.is_empty());
    }

    #[test]
    fn a_query_the_best_ordering_leaves_behind_is_a_projection_candidate() {
        let outcome = outcome(
            &[
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT count() FROM d.t WHERE c = 1",
                "SELECT count() FROM d.t WHERE a = 1",
            ],
            &[
                (&["a"], &[1000, 1000, 10], 10),
                (&[], &[1000, 1000, 1000], 12),
                (&["b"], &[20, 1000, 1000], 11),
                (&["c"], &[1000, 30, 1000], 11),
                (&["b", "c"], &[20, 200, 1000], 13),
            ],
        );
        let a = analyze(&outcome).unwrap();
        assert_eq!(outcome.trials[a.best].key, ["b", "c"]);
        // q3 reads the whole table under (b, c) and 1% under (a).
        assert_eq!(a.hints.len(), 1);
        assert_eq!(a.hints[0].query, "q3");
        assert_eq!(a.hints[0].better_order_by, ["a"]);
        assert_eq!(a.hints[0].better_bytes_on_disk, 10);
        assert_eq!(a.hints[0].read_share_with_projection, None);
        // (20 + 200 + 10) rows of 3 x 1,000, put together from the trials.
        let with = a.with_projections.unwrap();
        assert!((with - 0.230 / 3.0).abs() < 1e-9, "{}", with);
        assert!(!a.projections_measured);

        // The table was built with the projection and q3 read 12 rows on it: the figures
        // are the measured ones.
        let check = |q3_rows: u64| ProjectionCheck {
            projections: vec![vec!["a".to_string()]],
            trial: {
                let mut trial = outcome.trials[4].clone();
                trial.queries[2].read_rows = q3_rows;
                trial.bytes_on_disk = 23;
                trial
            },
        };
        let mut built = outcome.clone();
        built.projection_check = Some(check(12));
        let a = analyze(&built).unwrap();
        assert_eq!(a.hints.len(), 1);
        assert_eq!(a.hints[0].read_share_with_projection, Some(0.012));
        assert!(a.projections_measured);
        assert_eq!(a.bytes_with_projections, Some(23));
        let with = a.with_projections.unwrap();
        assert!((with - 0.232 / 3.0).abs() < 1e-9, "{}", with);
        // ClickHouse did not take the projection: q3 still reads the whole table with it.
        built.projection_check = Some(check(1000));
        let a = analyze(&built).unwrap();
        assert!(a.hints.is_empty(), "{:?}", a.hints);
        assert_eq!(a.with_projections, None);
        assert!(!a.projections_measured);

        // The same rows read, but under (a) the index selects every granule for q3: the
        // query reads in key order and its LIMIT stops it. A projection would not be used.
        let mut stops_early = outcome.clone();
        stops_early.trials[0].queries[2].marks = 10;
        let a = analyze(&stops_early).unwrap();
        assert!(a.hints.is_empty(), "{:?}", a.hints);
        assert_eq!(a.with_projections, None);
    }

    #[test]
    fn queries_no_ordering_changes_are_set_apart() {
        let outcome = outcome(
            &[
                "SELECT count() FROM d.t",
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT sum(c) FROM d.t",
                "SELECT max(c) FROM d.t",
                "SELECT count() FROM d.t WHERE a = 1",
                "SELECT c FROM d.t LIMIT 1",
            ],
            &[
                (&["a"], &[1, 1000, 1000, 1000, 10, 20], 10),
                (&[], &[1, 1000, 1000, 1000, 1000, 20], 10),
                (&["b"], &[1, 5, 1000, 1000, 1000, 21], 10),
            ],
        );
        let a = analyze(&outcome).unwrap();
        assert_eq!(outcome.trials[a.best].key, ["b"]);
        // q1 is answered without reading, q3 and q4 scan the table whatever its order, and
        // q6 stops after the first granule. q2 and q5 depend on the key.
        assert_eq!(a.unaffected, [0, 2, 3, 5]);
        assert_eq!(label_ranges(&a.queries, &a.unaffected), "q1, q3, q4, q6");
        assert_eq!(label_ranges(&a.queries, &[0, 1, 2, 4]), "q1–q3, q5");
        // Today q2 and q5 read (1000 + 10) of 2 x 1,000 rows, under (b) (5 + 1000).
        let (today, best) = a.rest_share.unwrap();
        assert!((today - 0.505).abs() < 1e-9 && (best - 0.5025).abs() < 1e-9);

        // With one ordering there is nothing to compare.
        let single = super::tests::outcome(&ONE_QUERY, &[(&["a"], &[500], 10)]);
        assert!(analyze(&single).unwrap().unaffected.is_empty());
    }

    #[test]
    fn suggested_statements() {
        let mut table = outcome(&ONE_QUERY, &[(&["a"], &[1], 1)]).table;
        let key = ["b".to_string(), "toYYYYMM(day)".to_string()];
        assert_eq!(
            copy_sql(&table, &key),
            [
                "CREATE TABLE d.t_chordin AS d.t\nENGINE = MergeTree ORDER BY (b, toYYYYMM(day));",
                "INSERT INTO d.t_chordin SELECT * FROM d.t;"
            ]
        );
        assert_eq!(
            projection_sql(&copy_name(&table), &projection_name(&key), &key),
            [
                "ALTER TABLE d.t_chordin ADD PROJECTION by_b_toyyyymm_day (SELECT * ORDER BY b, toYYYYMM(day));",
                "ALTER TABLE d.t_chordin MATERIALIZE PROJECTION by_b_toyyyymm_day;"
            ]
        );

        table.name = "t-1".to_string();
        table.engine = "ReplacingMergeTree".to_string();
        table.engine_args = vec!["ver".to_string()];
        table.partition_key = "toYear(day)".to_string();
        table.settings = vec!["index_granularity = 1024".to_string()];
        assert!(copy_sql(&table, &key)[0].ends_with("SETTINGS index_granularity = 1024;"));
        table.settings = vec![
            "index_granularity = 8192".to_string(),
            "allow_nullable_key = 1".to_string(),
        ];
        assert!(copy_sql(&table, &key)[0].ends_with("SETTINGS allow_nullable_key = 1;"));
        table.settings = vec!["index_granularity = 1024".to_string()];
        assert_eq!(
            copy_sql(&table, &key)[0],
            "CREATE TABLE d.`t-1_chordin` AS d.`t-1`\nENGINE = ReplacingMergeTree(ver) PARTITION BY toYear(day) ORDER BY (b, toYYYYMM(day)) SETTINGS index_granularity = 1024;"
        );
    }
}
