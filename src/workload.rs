//! The workload: the SELECT statements every candidate ordering is measured with.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::sql;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    /// `q1`, `q2`, ... in file order.
    pub label: String,
    pub sql: String,
    /// How much this query counts in the ranking. 1 unless a `-- weight: N` comment
    /// precedes the statement.
    pub weight: f64,
}

/// The largest weight a query can have. The limit keeps the sum of the weights, and with it
/// every share, a finite number.
pub const MAX_WEIGHT: f64 = 1e9;

pub fn valid_weight(weight: f64) -> bool {
    weight > 0.0 && weight <= MAX_WEIGHT
}

/// Reads a file of semicolon-separated statements. Returns the SELECT statements and a note
/// for every statement that was left out.
pub fn load(path: &Path) -> Result<(Vec<Query>, Vec<String>)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    Ok(parse(&text))
}

pub fn parse(text: &str) -> (Vec<Query>, Vec<String>) {
    let mut queries = Vec::new();
    let mut notes = Vec::new();
    // Some editors put a byte order mark in front of the text.
    let text = text.trim_start_matches('\u{feff}');
    for statement in sql::split_statements(text) {
        let offset = sql::leading_code_offset(&statement);
        let body = &statement[offset..];
        let is_select = sql::starts_with_keyword(body, "SELECT")
            || sql::starts_with_keyword(body, "WITH")
            || body.starts_with('(');
        if !is_select {
            notes.push(format!(
                "statement left out of the workload (not a SELECT): {}",
                first_line(body)
            ));
            continue;
        }
        // The same file cannot be written once per ordering: the second run fails, and the
        // query would count as the whole table under every ordering but the first.
        if sql::find_keyword_pair(body, "INTO", "OUTFILE").is_some() {
            notes.push(format!(
                "statement left out of the workload (INTO OUTFILE writes a file): {}",
                first_line(body)
            ));
            continue;
        }
        let label = format!("q{}", queries.len() + 1);
        let weight = match weight_in(&statement[..offset]) {
            None => 1.0,
            Some(Ok(weight)) => weight,
            Some(Err(written)) => {
                notes.push(format!(
                    "{} counts once: its weight is written as \"{}\", which is not a number above 0 and up to {}",
                    label, written, MAX_WEIGHT
                ));
                1.0
            }
        };
        queries.push(Query {
            label,
            sql: body.to_string(),
            weight,
        });
    }
    (queries, notes)
}

/// Finds `weight: 12` or `weight = 12` in the comments in front of a statement: the weight,
/// or what stands in its place when that is not a weight a query can have. None when the
/// comments say nothing about a weight.
fn weight_in(comments: &str) -> Option<Result<f64, String>> {
    let lower = comments.to_ascii_lowercase();
    // The word "weight" with `:` or `=` after it. "-- lightweight lookup" and "-- no weight
    // here" are passed over.
    let mut refused = None;
    for (at, word) in lower.match_indices("weight") {
        if lower[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let rest = lower[at + word.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) else {
            continue;
        };
        // What is written up to the next blank: `12`, `2.5`, `1e3`, and also `1,000` or
        // `many`, which are not numbers.
        let written = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches("*/");
        match written.parse::<f64>() {
            Ok(weight) if valid_weight(weight) => return Some(Ok(weight)),
            _ => {
                refused.get_or_insert_with(|| written.to_string());
            }
        }
    }
    refused.map(Err)
}

pub fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 100 {
        let cut: String = line.chars().take(97).collect();
        format!("{}...", cut)
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_selects_and_reads_weights() {
        let text = "CREATE TABLE x (a UInt8) ENGINE = Memory;\n\
                    SELECT 1;\n\
                    -- weight: 12.5\nWITH 1 AS one SELECT one;\n\
                    /* weight = 3 */ (SELECT 2) UNION ALL (SELECT 3);\n";
        let (queries, notes) = parse(text);
        assert_eq!(queries.len(), 3);
        assert_eq!(notes.len(), 1);
        assert_eq!(queries[0].label, "q1");
        assert_eq!(queries[0].weight, 1.0);
        assert_eq!(queries[1].sql, "WITH 1 AS one SELECT one");
        assert_eq!(queries[1].weight, 12.5);
        assert_eq!(queries[2].weight, 3.0);
        assert_eq!(
            weight_in("-- lightweight lookup\n-- weight: 5\n"),
            Some(Ok(5.0))
        );
        assert_eq!(weight_in("-- no number here: weight\n"), None);
        assert_eq!(weight_in("-- lightweight: 5\n"), None);
        assert_eq!(weight_in("/* weight=1e3 */"), Some(Ok(1000.0)));
        assert_eq!(weight_in("-- weight: .5\n"), Some(Ok(0.5)));
        // A weight that is zero, or so large that the shares would stop being numbers,
        // is not taken, and neither is one that is not a number.
        assert_eq!(weight_in("-- weight: 0\n"), Some(Err("0".to_string())));
        assert_eq!(weight_in("-- weight: -5\n"), Some(Err("-5".to_string())));
        assert_eq!(
            weight_in("-- weight: 1,000 calls\n"),
            Some(Err("1,000".to_string()))
        );
        assert_eq!(weight_in("-- weight: 5x\n"), Some(Err("5x".to_string())));
        assert_eq!(
            weight_in("-- weight: 2500000000\n"),
            Some(Err("2500000000".to_string()))
        );
        assert!(matches!(
            weight_in(&format!("-- weight: {}\n", "9".repeat(400))),
            Some(Err(_))
        ));
        // A line that is not understood does not hide a weight on another line.
        assert_eq!(weight_in("-- weight: many\n-- weight: 4\n"), Some(Ok(4.0)));
    }

    #[test]
    fn leaves_out_a_query_that_writes_a_file() {
        let (queries, notes) =
            parse("SELECT 1 INTO OUTFILE 'one.tsv';\nSELECT 'INTO OUTFILE' AS words;\n");
        assert_eq!(queries.len(), 1);
        // However the two words are spaced.
        let (spaced, _) = parse("SELECT 1\nINTO  OUTFILE 'one.tsv';\nSELECT 2;\n");
        assert_eq!(spaced.len(), 1);
        assert_eq!(spaced[0].sql, "SELECT 2");
        assert_eq!(queries[0].label, "q1");
        assert_eq!(queries[0].sql, "SELECT 'INTO OUTFILE' AS words");
        assert_eq!(
            notes,
            ["statement left out of the workload (INTO OUTFILE writes a file): SELECT 1 INTO OUTFILE 'one.tsv'"]
        );
    }

    #[test]
    fn says_which_weights_it_did_not_take() {
        let text = "\u{feff}-- weight: 2500000000\nSELECT 1;\n-- weight: 7\nSELECT 2;\n";
        let (queries, notes) = parse(text);
        assert_eq!(queries.len(), 2);
        assert_eq!((queries[0].weight, queries[1].weight), (1.0, 7.0));
        assert_eq!(
            notes,
            ["q1 counts once: its weight is written as \"2500000000\", which is not a number above 0 and up to 1000000000"]
        );
    }
}
