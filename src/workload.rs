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
        queries.push(Query {
            label: format!("q{}", queries.len() + 1),
            sql: body.to_string(),
            weight: weight_in(&statement[..offset]).unwrap_or(1.0),
        });
    }
    (queries, notes)
}

/// Finds `weight: 12` or `weight = 12` in the comments in front of a statement.
fn weight_in(comments: &str) -> Option<f64> {
    let lower = comments.to_ascii_lowercase();
    // The first "weight" that is followed by a number counts; "-- lightweight lookup" is
    // passed over.
    lower.match_indices("weight").find_map(|(at, word)| {
        let rest = lower[at + word.len()..].trim_start();
        let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('='))?;
        let number: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        number.parse::<f64>().ok().filter(|w| valid_weight(*w))
    })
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
            Some(5.0)
        );
        assert_eq!(weight_in("-- no number here: weight\n"), None);
        // A weight that is zero, or so large that the shares would stop being numbers,
        // is not taken.
        assert_eq!(weight_in("-- weight: 0\n"), None);
        assert_eq!(
            weight_in(&format!("-- weight: {}\n", "9".repeat(400))),
            None
        );
    }
}
