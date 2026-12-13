//! The record of a run: every input, every trial and the conclusions drawn from them, as
//! JSON. It is written for a program or an agent that picks the work up later, and it is
//! what `chordin show` turns back into the report for people.
//!
//! The conclusions come first and the trials take one line each, so that the head of the
//! file answers most questions and the rest can be searched line by line.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::report::{
    analyze, copy_name, copy_sql, hint_names, projection_sql, score, table_name, times_less, Slower,
};
use crate::run::{Outcome, ProjectionCheck, RunInfo};
use crate::schema::Table;
use crate::trial::{QueryMetric, Trial, METHOD};
use crate::workload::{valid_weight, Query, MAX_WEIGHT};

const FORMAT: &str = "chordin-record/1";

const HOW_TO_READ: [&str; 12] = [
    "summary holds the conclusions; everything in it is derived from trials and can be recomputed",
    "read_share: share of the table's rows the queries read under an ordering, averaged over the queries by weight (0.27 = 27%); lower is better and the ranking sorts by it",
    "trials: one line per ordering, best first; orderings whose read_share prints the same are a tie, which goes to the ordering the table has today, then to the shorter key, then to the smaller table on disk",
    "trials[].read_rows, read_bytes, marks, duration_ms, errors: one entry per query, in the order of queries",
    "trials[].read_from_projections, when present: per query, the projections ClickHouse read it from under that ordering, by name; an empty list is a query read from the table itself; the trial tables have the projections of the table, which are in table.projections, and a name that is not among them, such as _statistics_projection, is what ClickHouse keeps about the parts of any table; summary.queries[].best_reads_projections is the same for the best ordering",
    "trials[].rank is the number the report for people prints; it is null for an ordering that reads no less than a shorter ordering it extends, which that report leaves out",
    "bytes_on_disk and every row count are those of the trial tables, which hold run.sample_rows rows; when run.table_rows is set the data file is a sample and granules were shrunk to run.granule_rows rows to keep pruning as fine as on the real table; read shares measured that way carry over to the real table, the difference in bytes_on_disk between two orderings does not, because the real table has longer runs of equal values to compress",
    "duration_ms is wall time on the machine that ran the trials, single-threaded; it is not used for the ranking",
    "summary.unaffected_queries: queries that read about the same under every ordering tried (the most any ordering reads is within 5% of the least), so no sort key over these columns changes them; summary.read_share_of_the_rest is the read share over the other queries, under the current and the best ordering",
    "summary.slower_in_trials, when present: queries that read no more rows under the best ordering than under the current one and still took at least twice as long, and at least 100 ms longer, in their trial; duration_ms is wall time on one machine, so this names what to time on the real table and measures nothing; a sort or a window that follows the current key is work the rows read do not show",
    "summary.projection_candidates: queries the best ordering leaves expensive although the index of another ordering serves them; when projection_trial is present, chordin built the table under the best ordering with the projections in projection_trial.projections and ran the queries on it; a query that ClickHouse did not read from its projection is not a candidate, and a note names it; read_share_with_projection, summary.read_share_with_projections and summary.bytes_on_disk_with_projections are measured on that table; without projection_trial, read_share_with_projections is put together from separate trials",
    "chordin show <this file> prints the report for people again without running anything",
];

#[derive(Serialize, Deserialize)]
struct RunSection {
    #[serde(flatten)]
    info: RunInfo,
    seconds: f64,
    /// Rows in every trial table.
    sample_rows: u64,
    #[serde(default)]
    measured_with: Vec<String>,
}

#[derive(Serialize)]
struct Standing {
    rank: Option<usize>,
    order_by: Vec<String>,
    read_share: f64,
    bytes_on_disk: u64,
}

#[derive(Serialize)]
struct QuerySummary {
    query: String,
    filter: String,
    weight: f64,
    current_rows: u64,
    best_rows: u64,
    current_share: f64,
    best_share: f64,
    /// Above 1: reads that many times less under the best ordering. Below 1: more.
    reads_less_by: Option<f64>,
    least_rows: u64,
    least_order_by: Vec<String>,
    /// The projections of the table the query is read from under the best ordering.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    best_reads_projections: Vec<String>,
}

#[derive(Serialize)]
struct ProjectionCandidate {
    query: String,
    read_share_under_best: f64,
    better_order_by: Vec<String>,
    read_share_under_better: f64,
    bytes_on_disk_sorted_that_way: u64,
    /// What the query read on the table built with the projection.
    #[serde(skip_serializing_if = "Option::is_none")]
    read_share_with_projection: Option<f64>,
    sql: Vec<String>,
}

#[derive(Serialize)]
struct RestShare {
    current: f64,
    best: f64,
}

#[derive(Serialize)]
struct Summary {
    orderings_tried: usize,
    orderings_ranked: usize,
    best: Standing,
    current: Standing,
    no_key: Option<Standing>,
    /// How many times less the queries read under the best ordering than today.
    reads_less_by: Option<f64>,
    queries: Vec<QuerySummary>,
    unaffected_queries: Vec<String>,
    read_share_of_the_rest: Option<RestShare>,
    /// Queries that took much longer under the best ordering without reading more.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    slower_in_trials: Vec<Slower>,
    projection_candidates: Vec<ProjectionCandidate>,
    read_share_with_projections: Option<f64>,
    /// Size of the table that was built with the projections.
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_on_disk_with_projections: Option<u64>,
    /// Statements that rebuild the table under the best ordering. Empty when the current
    /// ordering is the best.
    rebuild_sql: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct TrialLine {
    #[serde(default)]
    rank: Option<usize>,
    order_by: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    current: bool,
    #[serde(default)]
    read_share: f64,
    bytes_on_disk: u64,
    rows: u64,
    parts: u64,
    seconds: f64,
    read_rows: Vec<u64>,
    read_bytes: Vec<u64>,
    marks: Vec<u64>,
    duration_ms: Vec<u64>,
    /// Present when a query failed under this ordering: null for the queries that ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<Option<String>>,
    /// Present when ClickHouse read a query from a projection under this ordering: the
    /// names per query, an empty list for the queries read from the table itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    read_from_projections: Vec<Vec<String>>,
}

/// The table under the best ordering with projections: a trial line, plus the sort order
/// of each projection.
#[derive(Serialize, Deserialize)]
struct ProjectionTrialLine {
    projections: Vec<Vec<String>>,
    #[serde(flatten)]
    trial: TrialLine,
}

#[derive(Serialize)]
struct RecordOut<'a> {
    format: &'static str,
    how_to_read: &'static [&'static str],
    run: RunSection,
    summary: Summary,
    table: &'a Table,
    queries: &'a [Query],
    trials: Vec<TrialLine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_trial: Option<ProjectionTrialLine>,
    notes: &'a [String],
}

#[derive(Deserialize)]
struct RecordIn {
    format: String,
    run: RunSection,
    table: Table,
    queries: Vec<Query>,
    trials: Vec<TrialLine>,
    #[serde(default)]
    projection_trial: Option<ProjectionTrialLine>,
    #[serde(default)]
    notes: Vec<String>,
}

/// Shares keep six decimals: enough to tell any two orderings apart, short enough to read.
fn share(value: f64) -> f64 {
    (value * 1e6).round() / 1e6
}

fn hundredths(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// The record of a run as JSON text.
pub fn write(outcome: &Outcome) -> Result<String> {
    let a = analyze(outcome)?;
    let total = outcome.total_rows as f64;
    let standing = |trial: usize| Standing {
        rank: a.rank(trial),
        order_by: outcome.trials[trial].key.clone(),
        read_share: share(a.scores[trial]),
        bytes_on_disk: outcome.trials[trial].bytes_on_disk,
    };
    let improved = a.best != a.current;
    let best_key = &outcome.trials[a.best].key;
    let target = if improved {
        copy_name(&outcome.table)
    } else {
        table_name(&outcome.table)
    };
    let with_sql = !outcome.table.fixed_key_set();

    let summary = Summary {
        orderings_tried: outcome.trials.len(),
        orderings_ranked: a.listed.iter().filter(|l| **l).count(),
        best: standing(a.best),
        current: standing(a.current),
        no_key: a.no_key.map(standing),
        reads_less_by: times_less(a.scores[a.current], a.scores[a.best]).map(hundredths),
        queries: a
            .queries
            .iter()
            .map(|q| QuerySummary {
                query: q.label.clone(),
                filter: q.filter.clone(),
                weight: q.weight,
                current_rows: q.current_rows,
                best_rows: q.best_rows,
                current_share: share(q.current_rows as f64 / total),
                best_share: share(q.best_rows as f64 / total),
                reads_less_by: times_less(q.current_rows as f64, q.best_rows as f64)
                    .map(|t| (t * 1e4).round() / 1e4),
                least_rows: q.least_rows,
                least_order_by: q.least_order_by.clone(),
                best_reads_projections: q.best_projections.clone(),
            })
            .collect(),
        unaffected_queries: a
            .unaffected
            .iter()
            .map(|&i| a.queries[i].label.clone())
            .collect(),
        read_share_of_the_rest: a.rest_share.map(|(current, best)| RestShare {
            current: share(current),
            best: share(best),
        }),
        slower_in_trials: a.slower.clone(),
        projection_candidates: a
            .hints
            .iter()
            .zip(hint_names(&a.hints, &outcome.table))
            .map(|(h, name)| ProjectionCandidate {
                query: h.query.clone(),
                read_share_under_best: share(h.read_share_under_best),
                better_order_by: h.better_order_by.clone(),
                read_share_under_better: share(h.read_share_under_better),
                bytes_on_disk_sorted_that_way: h.better_bytes_on_disk,
                read_share_with_projection: h.read_share_with_projection.map(share),
                sql: if with_sql {
                    projection_sql(&target, &name, &h.better_order_by)
                } else {
                    Vec::new()
                },
            })
            .collect(),
        read_share_with_projections: a.with_projections.map(share),
        bytes_on_disk_with_projections: a.bytes_with_projections,
        rebuild_sql: if improved {
            copy_sql(&outcome.table, best_key)
        } else {
            Vec::new()
        },
    };

    let line = |trial: &Trial, rank: Option<usize>, current: bool, read_share: f64| {
        let column = |f: fn(&QueryMetric) -> u64| trial.queries.iter().map(f).collect();
        TrialLine {
            rank,
            order_by: trial.key.clone(),
            current,
            read_share: share(read_share),
            bytes_on_disk: trial.bytes_on_disk,
            rows: trial.rows,
            parts: trial.parts,
            seconds: hundredths(trial.seconds),
            read_rows: column(|m| m.read_rows),
            read_bytes: column(|m| m.read_bytes),
            marks: column(|m| m.marks),
            duration_ms: column(|m| m.duration_ms),
            errors: if trial.queries.iter().any(|m| m.error.is_some()) {
                trial.queries.iter().map(|m| m.error.clone()).collect()
            } else {
                Vec::new()
            },
            read_from_projections: if trial.queries.iter().any(|m| !m.projections.is_empty()) {
                trial
                    .queries
                    .iter()
                    .map(|m| m.projections.clone())
                    .collect()
            } else {
                Vec::new()
            },
        }
    };
    let trials = a
        .order
        .iter()
        .map(|&index| {
            line(
                &outcome.trials[index],
                a.rank(index),
                index == a.current,
                a.scores[index],
            )
        })
        .collect();
    let projection_trial = outcome
        .projection_check
        .as_ref()
        .map(|check| ProjectionTrialLine {
            projections: check.projections.clone(),
            trial: line(
                &check.trial,
                None,
                false,
                score(&check.trial, &outcome.queries, outcome.total_rows),
            ),
        });

    let record = RecordOut {
        format: FORMAT,
        how_to_read: &HOW_TO_READ,
        run: RunSection {
            info: outcome.run.clone(),
            seconds: hundredths(outcome.seconds),
            sample_rows: outcome.total_rows,
            measured_with: METHOD.iter().map(|m| m.to_string()).collect(),
        },
        summary,
        table: &outcome.table,
        queries: &outcome.queries,
        trials,
        projection_trial,
        notes: &outcome.notes,
    };
    let value = serde_json::to_value(&record).context("could not serialize the record")?;
    let mut text = String::new();
    layout(&mut text, &value, 0, false);
    text.push('\n');
    Ok(text)
}

/// Reads a record back into what a run returns.
pub fn read(text: &str) -> Result<Outcome> {
    let record: RecordIn = serde_json::from_str(text).context("not a chordin record")?;
    if !record.format.starts_with("chordin-record/") {
        bail!("not a chordin record: format is {:?}", record.format);
    }
    if record.run.sample_rows == 0 {
        bail!("the record has no rows in its trial tables");
    }
    if let Some(query) = record.queries.iter().find(|q| !valid_weight(q.weight)) {
        bail!(
            "{} has weight {:e}; a weight is a number above 0 and at most {:e}",
            query.label,
            query.weight,
            MAX_WEIGHT
        );
    }
    let queries = record.queries.len();
    let trial = |line: TrialLine| -> Result<Trial> {
        let complete = [
            line.read_rows.len(),
            line.read_bytes.len(),
            line.marks.len(),
            line.duration_ms.len(),
        ]
        .iter()
        .all(|n| *n == queries)
            && (line.errors.is_empty() || line.errors.len() == queries)
            && (line.read_from_projections.is_empty()
                || line.read_from_projections.len() == queries);
        if !complete {
            bail!(
                "the trial for ORDER BY ({}) does not have one entry per query",
                line.order_by.join(", ")
            );
        }
        let metrics = (0..queries)
            .map(|i| QueryMetric {
                read_rows: line.read_rows[i],
                read_bytes: line.read_bytes[i],
                marks: line.marks[i],
                selected_rows: None,
                duration_ms: line.duration_ms[i],
                error: line.errors.get(i).cloned().flatten(),
                projections: line
                    .read_from_projections
                    .get(i)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect();
        Ok(Trial {
            key: line.order_by,
            queries: metrics,
            rows: line.rows,
            bytes_on_disk: line.bytes_on_disk,
            parts: line.parts,
            seconds: line.seconds,
        })
    };
    let mut trials = Vec::with_capacity(record.trials.len());
    for line in record.trials {
        trials.push(trial(line)?);
    }
    let projection_check = match record.projection_trial {
        Some(line) => Some(ProjectionCheck {
            projections: line.projections,
            trial: trial(line.trial)?,
        }),
        None => None,
    };
    Ok(Outcome {
        run: record.run.info,
        current: record.table.sorting_key.clone(),
        table: record.table,
        queries: record.queries,
        trials,
        total_rows: record.run.sample_rows,
        notes: record.notes,
        seconds: record.run.seconds,
        work_dir: None,
        projection_check,
    })
}

/// Arrays under these keys get one line per element, however long the element is.
const ONE_LINE_PER_ELEMENT: [&str; 3] = ["trials", "queries", "columns"];
/// The value under this key takes one line, like a trial.
const ONE_LINE: &str = "projection_trial";
/// Anything else stays on one line up to this many characters.
const ONE_LINE_UP_TO: usize = 100;

/// `{"a": 1, "b": [2, 3]}`.
fn one_line(out: &mut String, value: &Value) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                one_line(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push_str(": ");
                one_line(out, item);
            }
            out.push('}');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// Pretty-prints `value`: short values on one line, long ones with a line per member.
fn layout(out: &mut String, value: &Value, indent: usize, elements_on_one_line: bool) {
    let mut flat = String::new();
    one_line(&mut flat, value);
    let short = flat.chars().count() + indent <= ONE_LINE_UP_TO;
    let pad = " ".repeat(indent + 2);
    match value {
        Value::Array(items) if !items.is_empty() && (!short || elements_on_one_line) => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                out.push_str(&pad);
                if elements_on_one_line {
                    one_line(out, item);
                } else {
                    layout(out, item, indent + 2, false);
                }
                out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() && (!short || indent == 0) => {
            out.push_str("{\n");
            for (i, (key, item)) in map.iter().enumerate() {
                out.push_str(&pad);
                out.push_str(&Value::String(key.clone()).to_string());
                out.push_str(": ");
                if key == ONE_LINE {
                    one_line(out, item);
                } else {
                    layout(
                        out,
                        item,
                        indent + 2,
                        ONE_LINE_PER_ELEMENT.contains(&key.as_str()),
                    );
                }
                out.push_str(if i + 1 < map.len() { ",\n" } else { "\n" });
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
        _ => out.push_str(&flat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_as_the_same_run() {
        let mut outcome = crate::report::tests::outcome(
            &[
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT count() FROM d.t WHERE a = 1",
            ],
            &[
                (&["a"], &[1000, 10], 10),
                (&[], &[1000, 1000], 12),
                (&["b"], &[20, 500], 11),
                (&["b", "a"], &[20, 500], 13),
            ],
        );
        outcome.trials[3].queries[1].error = Some("Code: 277. Index is not used".to_string());
        outcome.notes.push("a note".to_string());
        outcome.run.table_rows = Some(7000);

        let text = write(&outcome).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["format"], "chordin-record/1");
        assert_eq!(value["run"]["sample_rows"], 1000);
        assert_eq!(value["run"]["table_rows"], 7000);
        assert_eq!(value["summary"]["best"]["order_by"][0], "b");
        assert_eq!(value["summary"]["current"]["rank"], 2);
        // (a) reads 50.5% of the table over the two queries, (b) 26%.
        assert_eq!(value["summary"]["reads_less_by"], 1.94);
        assert_eq!(value["summary"]["queries"][0]["reads_less_by"], 50.0);
        assert_eq!(
            value["summary"]["projection_candidates"][0]["sql"][0],
            "ALTER TABLE d.t_chordin ADD PROJECTION by_a (SELECT * ORDER BY a);"
        );
        assert_eq!(value["trials"][0]["rank"], 1);
        // (b, a) reads no less than (b), so it has no rank; the keyless table comes last.
        assert_eq!(value["trials"][2]["order_by"][1], "a");
        assert!(value["trials"][2]["rank"].is_null());
        assert_eq!(value["trials"][3]["rank"], 3);
        assert_eq!(value["summary"]["orderings_ranked"], 3);
        assert_eq!(value["trials"][1]["current"], true);
        assert!(value["trials"][0].get("current").is_none());
        // The conclusions come before the data, and every trial has a line of its own.
        assert!(text.find("\"summary\"").unwrap() < text.find("\"trials\"").unwrap());
        let lines = text.lines().filter(|l| l.contains("\"read_rows\"")).count();
        assert_eq!(lines, 4);

        let again = read(&text).unwrap();
        assert_eq!(again.current, ["a"]);
        assert_eq!(again.total_rows, 1000);
        assert_eq!(again.trials.len(), 4);
        assert_eq!(
            again
                .trials
                .iter()
                .find(|t| t.key == ["b", "a"])
                .unwrap()
                .queries[1]
                .error
                .as_deref(),
            Some("Code: 277. Index is not used")
        );
        // Written again, the record is the same text.
        assert_eq!(write(&again).unwrap(), text);
        assert!(value.get("projection_trial").is_none());
        assert!(value["summary"]
            .get("bytes_on_disk_with_projections")
            .is_none());

        // With the table that has the projection, its figures are in the record and come
        // back out of it.
        let mut built = outcome.clone();
        let mut trial = built.trials[2].clone();
        trial.queries[1].read_rows = 10;
        trial.queries[1].error = None;
        trial.bytes_on_disk = 21;
        built.projection_check = Some(ProjectionCheck {
            projections: vec![vec!["a".to_string()]],
            trial,
        });
        let text = write(&built).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["projection_trial"]["projections"][0][0], "a");
        assert_eq!(value["projection_trial"]["order_by"][0], "b");
        assert_eq!(value["projection_trial"]["read_rows"][1], 10);
        assert_eq!(
            value["summary"]["projection_candidates"][0]["read_share_with_projection"],
            0.01
        );
        assert_eq!(value["summary"]["read_share_with_projections"], 0.015);
        assert_eq!(value["summary"]["bytes_on_disk_with_projections"], 21);
        let lines = text
            .lines()
            .filter(|l| l.contains("\"projection_trial\""))
            .count();
        assert_eq!(lines, 1);
        let again = read(&text).unwrap();
        assert_eq!(
            again.projection_check.as_ref().unwrap().trial.bytes_on_disk,
            21
        );
        assert_eq!(write(&again).unwrap(), text);

        assert!(read("{\"format\": \"something else\"}").is_err());
    }

    #[test]
    fn layout_keeps_short_values_on_one_line() {
        let value: Value = serde_json::from_str(
            r#"{"format": "x", "best": {"rank": 1, "order_by": ["a", "b"]},
                "trials": [{"rank": 1, "read_rows": [1, 2]}, {"rank": 2, "read_rows": [3, 4]}],
                "notes": []}"#,
        )
        .unwrap();
        let mut text = String::new();
        layout(&mut text, &value, 0, false);
        assert_eq!(
            text,
            "{\n  \"format\": \"x\",\n  \"best\": {\"rank\": 1, \"order_by\": [\"a\", \"b\"]},\n  \"trials\": [\n    {\"rank\": 1, \"read_rows\": [1, 2]},\n    {\"rank\": 2, \"read_rows\": [3, 4]}\n  ],\n  \"notes\": []\n}"
        );
        // Whatever the layout, it is still the same JSON.
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }
}
