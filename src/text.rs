//! The report for a person at a terminal: what to change, what it buys and what it costs,
//! before any table of numbers.

use anyhow::Result;

use crate::report::{
    analyze, and_list, copy_caveats, copy_name, copy_sql, factor, hint_names, human_bytes,
    human_seconds, label_ranges, pct, projection_sql, table_name, thousands, times_less, Analysis,
    NOTICEABLE,
};
use crate::run::Outcome;
use crate::schema::render_key;
use crate::sql::printable;

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Plain,
    Bold,
    Dim,
    /// Reads less than today.
    Good,
    /// Reads more than today.
    Bad,
    /// The ordering the table has today.
    Today,
    /// The ordering that reads least.
    Best,
    Sql,
}

#[derive(Clone, Copy)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub fn paint(&self, tone: Tone, text: &str) -> String {
        let code = match tone {
            Tone::Plain => return text.to_string(),
            Tone::Bold => "1",
            Tone::Dim => "2",
            Tone::Good => "32",
            Tone::Bad => "31",
            Tone::Today => "33",
            Tone::Best => "1;32",
            Tone::Sql => "36",
        };
        if !self.color || text.is_empty() {
            text.to_string()
        } else {
            format!("\x1b[{}m{}\x1b[0m", code, text)
        }
    }
}

struct Cell {
    text: String,
    tone: Tone,
}

fn cell(text: impl Into<String>, tone: Tone) -> Cell {
    Cell {
        text: text.into(),
        tone,
    }
}

fn plain(text: impl Into<String>) -> Cell {
    cell(text, Tone::Plain)
}

/// Columns the text takes on a terminal: two for a character that is drawn wide, as
/// Japanese, Chinese and Korean text and full-width forms are, and one for any other.
fn width(text: &str) -> usize {
    text.chars()
        .map(|c| {
            let wide = matches!(
                u32::from(c),
                0x1100..=0x115F
                    | 0x2E80..=0x303E
                    | 0x3041..=0x33FF
                    | 0x3400..=0x4DBF
                    | 0x4E00..=0x9FFF
                    | 0xA000..=0xA4CF
                    | 0xAC00..=0xD7A3
                    | 0xF900..=0xFAFF
                    | 0xFE30..=0xFE4F
                    | 0xFF00..=0xFF60
                    | 0xFFE0..=0xFFE6
                    | 0x1F300..=0x1F64F
                    | 0x20000..=0x3FFFD
            );
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}

/// Pads the cells into columns. Widths are taken from the text alone, the color goes on
/// afterwards, so the columns line up with and without it.
fn render_table(rows: &[Vec<Cell>], left_aligned: &[usize], indent: &str, style: Style) -> String {
    let columns = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            rows.iter()
                .filter_map(|r| r.get(c))
                .map(|cell| width(&cell.text))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::from(indent);
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                line.push_str("  ");
            }
            let pad = " ".repeat(widths[c] - width(&cell.text));
            let text = style.paint(cell.tone, &cell.text);
            if left_aligned.contains(&c) {
                line.push_str(&text);
                line.push_str(&pad);
            } else {
                line.push_str(&pad);
                line.push_str(&text);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// A horizontal bar of `width` characters at most, in eighths of a character.
fn bar(share: f64, width: usize) -> String {
    const PARTIAL: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (share.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut out = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        out.push(PARTIAL[eighths % 8 - 1]);
    }
    if out.is_empty() && share > 0.0 {
        out.push(PARTIAL[0]);
    }
    out
}

pub(crate) fn shorten(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    // As many characters as leave a column for the ellipsis.
    let mut cut = String::new();
    let mut used = 0;
    for c in text.chars() {
        used += width(c.encode_utf8(&mut [0; 4]));
        if used >= max {
            break;
        }
        cut.push(c);
    }
    format!("{}…", cut.trim_end())
}

/// Breaks prose into lines of `width` characters at most.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && self::width(&line) + 1 + self::width(word) > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

const PROSE_WIDTH: usize = 92;

fn prose(out: &mut String, text: &str) {
    for line in wrap(text, PROSE_WIDTH) {
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
}

fn sql_block(out: &mut String, statements: &[String], style: Style) {
    out.push('\n');
    for statement in statements {
        for line in statement.lines() {
            out.push_str("    ");
            out.push_str(&style.paint(Tone::Sql, line));
            out.push('\n');
        }
    }
    out.push('\n');
}

/// What happened to the rows a query reads.
enum Change {
    Less(Option<f64>),
    More(Option<f64>),
    Same,
}

fn change(before: u64, after: u64) -> Change {
    match times_less(before as f64, after as f64) {
        Some(t) if t >= NOTICEABLE => Change::Less(Some(t)),
        Some(t) if t <= 1.0 / NOTICEABLE => Change::More(Some(1.0 / t)),
        Some(_) => Change::Same,
        None if before == after => Change::Same,
        None if after == 0 => Change::Less(None),
        None => Change::More(None),
    }
}

impl Change {
    fn cell(&self) -> Cell {
        match self {
            Change::Less(Some(t)) => cell(format!("{}× less", factor(*t)), Tone::Good),
            Change::Less(None) => cell("reads nothing", Tone::Good),
            Change::More(Some(t)) => cell(format!("{}× more", factor(*t)), Tone::Bad),
            Change::More(None) => cell("read nothing before", Tone::Bad),
            Change::Same => cell("same", Tone::Dim),
        }
    }
}

/// The tone of a reading next to what the same query reads today: green from half, red
/// from double.
fn against_today(rows: u64, today: u64) -> Tone {
    if rows.saturating_mul(2) <= today && today > 0 {
        Tone::Good
    } else if rows >= today.saturating_mul(2) && rows > 0 {
        Tone::Bad
    } else {
        Tone::Plain
    }
}

/// Per-query columns are left out of the ranking beyond this many queries.
const QUERY_COLUMNS_UP_TO: usize = 8;

/// The outcome with every piece of text made safe to print. Names, queries and notes come
/// from the input files or from a record, and either may be somebody else's: left as it
/// is, an escape sequence in them could hide or rewrite what the terminal shows, including
/// the statements the report suggests to run.
fn printable_copy(outcome: &Outcome) -> Outcome {
    fn clean(text: &mut String) {
        if text.chars().any(|c| c.is_control() && c != '\n') {
            *text = printable(text);
        }
    }
    fn clean_all(texts: &mut [String]) {
        texts.iter_mut().for_each(clean);
    }
    let mut copy = outcome.clone();
    let run = &mut copy.run;
    for text in [
        &mut run.chordin,
        &mut run.clickhouse,
        &mut run.started_at,
        &mut run.schema,
        &mut run.data,
        &mut run.queries,
    ] {
        clean(text);
    }
    clean_all(&mut run.columns);
    let table = &mut copy.table;
    for text in [
        &mut table.database,
        &mut table.name,
        &mut table.engine,
        &mut table.partition_key,
    ] {
        clean(text);
    }
    clean_all(&mut table.engine_args);
    clean_all(&mut table.sorting_key);
    clean_all(&mut table.settings);
    clean_all(&mut table.notes);
    for projection in &mut table.projections {
        clean(&mut projection.name);
        clean(&mut projection.query);
    }
    for column in &mut table.columns {
        for text in [
            &mut column.name,
            &mut column.type_name,
            &mut column.default_kind,
            &mut column.default_expression,
            &mut column.compression_codec,
        ] {
            clean(text);
        }
    }
    for query in &mut copy.queries {
        clean(&mut query.label);
        clean(&mut query.sql);
    }
    for trial in &mut copy.trials {
        clean_all(&mut trial.key);
        for metric in &mut trial.queries {
            if let Some(error) = &mut metric.error {
                clean(error);
            }
            clean_all(&mut metric.projections);
        }
    }
    if let Some(check) = &mut copy.projection_check {
        for metric in &mut check.trial.queries {
            clean_all(&mut metric.projections);
        }
    }
    clean_all(&mut copy.current);
    clean_all(&mut copy.notes);
    copy
}

pub fn render(outcome: &Outcome, top: usize, style: Style) -> Result<String> {
    let outcome = &printable_copy(outcome);
    let a = analyze(outcome)?;
    let mut out = String::new();
    headline(&mut out, outcome, &a, style);
    queries(&mut out, outcome, &a, style);
    ranking(&mut out, outcome, &a, top, style);
    next(&mut out, outcome, &a, style);
    if !outcome.notes.is_empty() {
        out.push('\n');
        out.push_str(&style.paint(Tone::Bold, "notes"));
        out.push('\n');
        for note in &outcome.notes {
            for (i, line) in wrap(note, PROSE_WIDTH).iter().enumerate() {
                out.push_str(if i == 0 { "  " } else { "    " });
                out.push_str(&style.paint(Tone::Dim, line));
                out.push('\n');
            }
        }
    }
    Ok(out)
}

fn headline(out: &mut String, outcome: &Outcome, a: &Analysis, style: Style) {
    let dot = style.paint(Tone::Dim, "  ·  ");
    out.push_str(&format!(
        "{}{dot}{}{dot}{}\n",
        style.paint(Tone::Bold, &format!("chordin {}", outcome.run.chordin)),
        table_name(&outcome.table),
        outcome.table.engine,
    ));
    let counted =
        |n: usize, one: &str, many: &str| format!("{} {}", n, if n == 1 { one } else { many });
    let row_word = if outcome.total_rows == 1 {
        "row"
    } else {
        "rows"
    };
    let rows = match outcome.run.table_rows {
        Some(table_rows) if table_rows > outcome.total_rows => format!(
            "{} {}, a sample of {}",
            thousands(outcome.total_rows),
            row_word,
            thousands(table_rows)
        ),
        _ => format!("{} {}", thousands(outcome.total_rows), row_word),
    };
    out.push_str(&style.paint(
        Tone::Dim,
        &format!(
            "{}  ·  {}  ·  {} tried in {}",
            rows,
            counted(outcome.queries.len(), "query", "queries"),
            counted(outcome.trials.len(), "ordering", "orderings"),
            human_seconds(outcome.seconds)
        ),
    ));
    out.push_str("\n\n");

    const BAR: usize = 32;
    let today = &outcome.trials[a.current];
    let best = &outcome.trials[a.best];
    let (today_share, best_share) = (a.scores[a.current], a.scores[a.best]);
    let improved = a.best != a.current;
    let mut rows = vec![vec![
        cell("today", Tone::Today),
        plain(format!("ORDER BY {}", render_key(&today.key))),
        plain(pct(today_share)),
        cell(bar(today_share, BAR), Tone::Today),
    ]];
    if improved {
        rows.push(vec![
            cell("best", Tone::Best),
            cell(format!("ORDER BY {}", render_key(&best.key)), Tone::Bold),
            cell(pct(best_share), Tone::Best),
            cell(bar(best_share, BAR), Tone::Good),
        ]);
    }
    out.push_str(&render_table(&rows, &[0, 1, 3], "  ", style));
    out.push('\n');

    if !improved {
        // A table whose engine fixes the key columns can have a single ordering to try.
        let text = match outcome.trials.len() - 1 {
            0 => "No other ordering was tried.".to_string(),
            1 => "The other ordering reads no less of the table than the one it has today."
                .to_string(),
            others => format!(
                "None of the other {} orderings reads less of the table than the one it has today.",
                others
            ),
        };
        prose(out, &text);
        unaffected(out, a, improved);
        return;
    }
    match times_less(today_share, best_share) {
        Some(t) if t >= NOTICEABLE => out.push_str(&format!(
            "  The queries read {} of the table: {} on average instead of {}.\n",
            style.paint(Tone::Best, &format!("{}× less", factor(t))),
            pct(best_share),
            pct(today_share)
        )),
        _ => {
            let gain = if best.key.len() < today.key.len() {
                "with a shorter key"
            } else if best.bytes_on_disk < today.bytes_on_disk {
                "in a smaller table"
            } else {
                "with another key"
            };
            // A difference below the threshold can still show in the percentages, 93%
            // against 96%: then the sentence has both.
            let text = if pct(best_share) == pct(today_share) {
                format!(
                    "The queries read as much of the table as today, {} on average, {}.",
                    pct(best_share),
                    gain
                )
            } else {
                format!(
                    "The queries read about as much of the table as today, {} on average instead of {}, {}.",
                    pct(best_share),
                    pct(today_share),
                    gain
                )
            };
            prose(out, &text);
        }
    }

    let (mut less, mut same) = (0, 0);
    let mut more: Vec<&str> = Vec::new();
    for query in &a.queries {
        match change(query.current_rows, query.best_rows) {
            Change::Less(_) => less += 1,
            Change::More(_) => more.push(&query.label),
            Change::Same => same += 1,
        }
    }
    let mut parts = Vec::new();
    if less > 0 {
        parts.push(format!(
            "{} {} less",
            less,
            if less == 1 { "reads" } else { "read" }
        ));
    }
    if !more.is_empty() {
        parts.push(format!(
            "{} {} more ({})",
            more.len(),
            if more.len() == 1 { "reads" } else { "read" },
            more.join(", ")
        ));
    }
    if same > 0 {
        parts.push(format!("{} the same", same));
    }
    // With a single query the line above has said it all.
    if less == a.queries.len() && less > 1 {
        prose(out, &format!("All {} queries read less.", less));
    } else if a.queries.len() > 1 {
        prose(
            out,
            &format!("Of the {} queries: {}.", a.queries.len(), parts.join(", ")),
        );
    }

    unaffected(out, a, improved);

    // A change that rounds to nothing is left out: "(-0%)" says nothing.
    let growth = if today.bytes_on_disk > 0 {
        let percent = (best.bytes_on_disk as f64 / today.bytes_on_disk as f64 - 1.0) * 100.0;
        if percent.round() == 0.0 {
            String::new()
        } else {
            format!(" ({:+.0}%)", percent)
        }
    } else {
        String::new()
    };
    // The full table has more similar rows next to each other than a sample of it, and how
    // many more depends on the ordering: the change measured on a sample does not carry over.
    let sample = is_sample(outcome);
    prose(
        out,
        &format!(
            "On disk {} {} today and {} under the best ordering{}.{}",
            if sample {
                "the sample takes"
            } else {
                "these rows take"
            },
            human_bytes(today.bytes_on_disk),
            human_bytes(best.bytes_on_disk),
            growth,
            if sample {
                " The full table compresses better than a sample of it, by a different amount under each ordering, so its size can change by more or less than this."
            } else {
                ""
            }
        ),
    );
}

/// Whether the data file holds only part of the table's rows.
fn is_sample(outcome: &Outcome) -> bool {
    matches!(outcome.run.table_rows, Some(n) if n > outcome.total_rows)
}

/// Says which queries no ordering changes, and what the others read without them.
fn unaffected(out: &mut String, a: &Analysis, improved: bool) {
    let (some, all) = (a.unaffected.len(), a.queries.len());
    if some == 0 {
        return;
    }
    if some == all {
        prose(
            out,
            if all == 1 {
                "The query reads about the same under every ordering tried: a sort key over these columns does not change what it reads."
            } else {
                "Every query reads about the same under every ordering tried: a sort key over these columns does not change what they read."
            },
        );
        return;
    }
    let mut text = format!(
        "{} of the {} queries {} about the same under every ordering tried ({}).",
        some,
        all,
        if some == 1 { "reads" } else { "read" },
        label_ranges(&a.queries, &a.unaffected)
    );
    if let Some((today, best)) = a.rest_share {
        // One query has no average.
        let (others, of_the_table) = if all - some == 1 {
            ("The other one reads", "of the table")
        } else {
            ("The others read", "of the table on average")
        };
        // Two shares that print the same are not one "instead of" the other.
        text.push_str(&if improved && pct(best) != pct(today) {
            format!(
                " {} {} {} instead of {}.",
                others,
                pct(best),
                of_the_table,
                pct(today)
            )
        } else {
            format!(" {} {} {}.", others, pct(today), of_the_table)
        });
    }
    prose(out, &text);
}

fn queries(out: &mut String, outcome: &Outcome, a: &Analysis, style: Style) {
    let total = outcome.total_rows as f64;
    let improved = a.best != a.current;
    let weighted = a
        .queries
        .iter()
        .any(|q| (q.weight - 1.0).abs() > f64::EPSILON);

    let mut header = vec![plain(""), plain("")];
    if weighted {
        header.push(cell("weight", Tone::Dim));
    }
    header.push(cell("today", Tone::Dim));
    if improved {
        header.extend([plain(""), cell("best", Tone::Dim)]);
    }
    let numbers = header.len();
    let mut rows = vec![header];
    for (i, query) in a.queries.iter().enumerate() {
        let any_order = a.unaffected.contains(&i);
        let mut row = vec![
            cell(&query.label, Tone::Bold),
            plain(shorten(&query.filter, 64)),
        ];
        if weighted {
            row.push(plain(format!("×{}", query.weight)));
        }
        row.push(plain(pct(query.current_rows as f64 / total)));
        if improved {
            let delta = change(query.current_rows, query.best_rows);
            let tone = match delta {
                Change::Less(_) => Tone::Good,
                Change::More(_) => Tone::Bad,
                Change::Same => Tone::Plain,
            };
            row.push(cell("→", Tone::Dim));
            if query.fails_under_best {
                row.push(cell("failed", Tone::Bad));
                row.push(cell("counts as the whole table", Tone::Bad));
            } else if any_order {
                row.push(cell(pct(query.best_rows as f64 / total), tone));
                row.push(cell("same under every ordering", Tone::Dim));
            } else {
                row.push(cell(pct(query.best_rows as f64 / total), tone));
                row.push(delta.cell());
            }
        } else if any_order {
            row.push(cell("same under every ordering", Tone::Dim));
        }
        if a.hints.iter().any(|h| h.query == query.label) {
            row.push(cell("projection candidate", Tone::Today));
        }
        // A projection the table already has answers this query under the best ordering.
        // ClickHouse also lists what it keeps about every part of any table as a projection
        // (`_statistics_projection`); that one is there under every ordering.
        let of_the_table: Vec<&str> = query
            .best_projections
            .iter()
            .filter(|name| outcome.table.projections.iter().any(|p| &p.name == *name))
            .map(String::as_str)
            .collect();
        if !of_the_table.is_empty() {
            row.push(cell(
                format!("from projection {}", of_the_table.join(", ")),
                Tone::Dim,
            ));
        }
        rows.push(row);
    }
    out.push('\n');
    out.push_str(&style.paint(Tone::Bold, "queries"));
    out.push_str(&style.paint(Tone::Dim, "  share of the table's rows each one reads"));
    out.push('\n');
    // The label and the filter, then whatever follows the last column of numbers.
    out.push_str(&render_table(
        &rows,
        &[0, 1, numbers, numbers + 1, numbers + 2],
        "  ",
        style,
    ));
}

fn ranking(out: &mut String, outcome: &Outcome, a: &Analysis, top: usize, style: Style) {
    let total = outcome.total_rows as f64;
    let listed: Vec<usize> = a.order.iter().copied().filter(|&t| a.listed[t]).collect();
    // The top of the list, then the current ordering and the keyless table wherever they rank.
    let mut shown: Vec<usize> = (0..listed.len().min(top.max(1))).collect();
    for extra in [Some(a.current), a.no_key].into_iter().flatten() {
        if let Some(rank) = listed.iter().position(|&t| t == extra) {
            if !shown.contains(&rank) {
                shown.push(rank);
            }
        }
    }
    shown.sort_unstable();

    let per_query = outcome.queries.len() <= QUERY_COLUMNS_UP_TO;
    let mut header = vec![
        cell("#", Tone::Dim),
        cell("ORDER BY", Tone::Dim),
        cell("read", Tone::Dim),
        plain(""),
        cell("on disk", Tone::Dim),
    ];
    if per_query {
        header.extend(outcome.queries.iter().map(|q| cell(&q.label, Tone::Dim)));
    }
    let mut rows = vec![header];
    let mut previous: Option<usize> = None;
    for rank in shown {
        if previous.is_some_and(|p| rank > p + 1) {
            rows.push(vec![plain(""), cell("…", Tone::Dim)]);
        }
        previous = Some(rank);
        let index = listed[rank];
        let trial = &outcome.trials[index];
        let (key_tone, share_tone, bar_tone, mark) = if index == a.current {
            (Tone::Today, Tone::Today, Tone::Today, "← today")
        } else if index == a.best {
            (Tone::Bold, Tone::Best, Tone::Good, "")
        } else if Some(index) == a.no_key {
            (Tone::Dim, Tone::Plain, Tone::Dim, "← no key")
        } else {
            (Tone::Plain, Tone::Plain, Tone::Dim, "")
        };
        let mut row = vec![
            cell((rank + 1).to_string(), Tone::Dim),
            cell(render_key(&trial.key), key_tone),
            cell(pct(a.scores[index]), share_tone),
            cell(bar(a.scores[index], 12), bar_tone),
            plain(human_bytes(trial.bytes_on_disk)),
        ];
        if per_query {
            for (metric, query) in trial.queries.iter().zip(&a.queries) {
                row.push(match metric.error {
                    Some(_) => cell("failed", Tone::Bad),
                    None if index == a.current => plain(pct(metric.read_rows as f64 / total)),
                    None => cell(
                        pct(metric.read_rows as f64 / total),
                        against_today(metric.read_rows, query.current_rows),
                    ),
                });
            }
        }
        if !mark.is_empty() {
            row.push(cell(mark, key_tone));
        }
        rows.push(row);
    }
    out.push('\n');
    out.push_str(&style.paint(Tone::Bold, "ranking"));
    // "By weight" only when some query has one: with none it is a plain average.
    let weighted = a
        .queries
        .iter()
        .any(|q| (q.weight - 1.0).abs() > f64::EPSILON);
    out.push_str(&style.paint(
        Tone::Dim,
        if weighted {
            "  read: share of the table's rows the queries read, averaged by their weights"
        } else {
            "  read: share of the table's rows the queries read, averaged over the queries"
        },
    ));
    out.push('\n');
    let mark_column = rows[0].len();
    out.push_str(&render_table(&rows, &[1, 3, mark_column], "  ", style));
    let hidden = a.order.len() - listed.len();
    if hidden > 0 {
        out.push_str(&style.paint(
            Tone::Dim,
            &if hidden == 1 {
                "  not listed: 1 ordering that reads no less than a shorter ordering it extends"
                    .to_string()
            } else {
                format!(
                    "  not listed: {} orderings that read no less than a shorter ordering they extend",
                    hidden
                )
            },
        ));
        out.push('\n');
    }
}

/// A sentence that names the queries that took much longer in their trial under the best
/// ordering although they read no more rows there. None when there is no such query.
fn slower(a: &Analysis) -> Option<String> {
    if a.slower.is_empty() {
        return None;
    }
    let labels: Vec<&str> = a.slower.iter().map(|s| s.query.as_str()).collect();
    let one = labels.len() == 1;
    let (today, best): (u64, u64) = a
        .slower
        .iter()
        .fold((0, 0), |(t, b), s| (t + s.current_ms, b + s.best_ms));
    Some(format!(
        "{} {} no more rows under the best ordering, and took {} ms in the trial against {} ms under today's. A sort or a window that follows today's key is work the rows read do not show: time {} first.",
        and_list(&labels),
        if one { "reads" } else { "read" },
        thousands(best),
        thousands(today),
        if one { "this query" } else { "these queries" },
    ))
}

fn next(out: &mut String, outcome: &Outcome, a: &Analysis, style: Style) {
    let improved = a.best != a.current;
    if !improved && a.hints.is_empty() {
        return;
    }
    let best = &outcome.trials[a.best];
    out.push('\n');
    out.push_str(&style.paint(Tone::Bold, "next"));
    out.push('\n');
    let target = if improved {
        prose(
            out,
            "Build the table again under the best ordering, next to the one you have, and time your queries on both. chordin ranks by rows read, and run time does not always follow:",
        );
        sql_block(out, &copy_sql(&outcome.table, &best.key), style);
        // What to know about the copy before building it, and which queries to time first.
        let mut after = copy_caveats(&outcome.table, &best.key);
        after.extend(slower(a));
        for paragraph in &after {
            prose(out, paragraph);
        }
        if !after.is_empty() && !a.hints.is_empty() {
            out.push('\n');
        }
        copy_name(&outcome.table)
    } else {
        table_name(&outcome.table)
    };

    // On an engine that merges rows by their key a projection needs more thought than two
    // statements, so for those the finding is stated and the statements are left out.
    let statements = !outcome.table.fixed_key_set();
    for (hint, name) in a.hints.iter().zip(hint_names(&a.hints, &outcome.table)) {
        let finding = format!(
            "{} reads {} of the table under {}, and {} of a table sorted by {}.",
            hint.query,
            pct(hint.read_share_under_best),
            render_key(&best.key),
            pct(hint.read_share_under_better),
            render_key(&hint.better_order_by)
        );
        if statements {
            prose(
                out,
                &format!(
                    "{} A projection keeps the rows a second time in that order, inside the table:",
                    finding
                ),
            );
            sql_block(
                out,
                &projection_sql(&target, &name, &hint.better_order_by),
                style,
            );
        } else {
            prose(out, &finding);
        }
    }
    if let (Some(share), Some(bytes), true) =
        (a.with_projections, a.bytes_with_projections, statements)
    {
        // The table with the projections was built: these are its figures.
        let each: Vec<String> = a
            .hints
            .iter()
            .filter_map(|h| {
                h.read_share_with_projection
                    .map(|read| format!("{} {}", h.query, pct(read)))
            })
            .collect();
        prose(
            out,
            &format!(
                "chordin built that table to check. With the {} the queries read {} of the table on average ({}), and {} {} on disk instead of {}.",
                if a.hints.len() == 1 { "projection" } else { "projections" },
                pct(share),
                each.join(", "),
                if is_sample(outcome) { "the sample takes" } else { "these rows take" },
                human_bytes(bytes),
                human_bytes(best.bytes_on_disk)
            ),
        );
    } else if let (Some(share), true) = (a.with_projections, statements) {
        let extra: u64 = a.hints.iter().map(|h| h.better_bytes_on_disk).sum();
        let (it, projection) = if a.hints.len() == 1 {
            ("it", "the projection")
        } else {
            ("them", "the projections")
        };
        prose(
            out,
            &format!(
                "With {} the queries would read about {} of the table on average. That figure is put together from separate trials: chordin did not build {}. Expect it to add about what a table in that order takes, {} for {}.",
                it,
                pct(share),
                projection,
                human_bytes(extra),
                if is_sample(outcome) { "the sample" } else { "these rows" }
            ),
        );
    }
    // A block of statements ends with an empty line; the section does not.
    while out.ends_with("\n\n") {
        out.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(texts: &[&str]) -> Vec<Cell> {
        texts.iter().map(|t| plain(*t)).collect()
    }

    #[test]
    fn table_alignment() {
        let rows = vec![
            cells(&["#", "ORDER BY", "read"]),
            cells(&["1", "(a)", "3.1%"]),
            cells(&["12", "(a, b)", "42%"]),
        ];
        let plain_style = Style { color: false };
        assert_eq!(
            render_table(&rows, &[1], "", plain_style),
            " #  ORDER BY  read\n 1  (a)       3.1%\n12  (a, b)     42%\n"
        );
        // Color changes no width: without the escape sequences the table is the same.
        let mut colored = rows;
        colored[1][2].tone = Tone::Good;
        let text = render_table(&colored, &[1], "", Style { color: true });
        assert!(text.contains("\x1b[32m3.1%\x1b[0m"), "{:?}", text);
        assert_eq!(
            text.replace("\x1b[32m", "").replace("\x1b[0m", ""),
            " #  ORDER BY  read\n 1  (a)       3.1%\n12  (a, b)     42%\n"
        );
    }

    #[test]
    fn bars() {
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(0.5, 4), "██");
        assert_eq!(bar(0.53125, 4), "██▏");
        assert_eq!(bar(0.0001, 4), "▏");
        assert_eq!(bar(0.0, 4), "");
        assert_eq!(bar(1.03, 4), "████");
    }

    #[test]
    fn changes() {
        assert_eq!(change(1000, 130).cell().text, "7.7× less");
        assert_eq!(change(50, 63_000).cell().text, "1,260× more");
        assert_eq!(change(1000, 990).cell().text, "same");
        assert_eq!(change(1000, 0).cell().text, "reads nothing");
        assert_eq!(change(0, 0).cell().text, "same");
    }

    #[test]
    fn report_says_what_changes_and_what_it_costs() {
        let outcome = crate::report::tests::outcome(
            &[
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT count() FROM d.t WHERE c = 1",
                "SELECT count() FROM d.t WHERE a = 1",
            ],
            &[
                (&["a"], &[1000, 1000, 10], 10),
                (&[], &[1000, 1000, 1000], 12),
                (&["b"], &[20, 1000, 1000], 11),
                (&["b", "c"], &[20, 200, 1000], 13),
                (&["b", "c", "a"], &[20, 200, 1000], 13),
            ],
        );
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(!text.contains('\x1b'), "{}", text);
        for expected in [
            "today  ORDER BY (a)     67%  █████████████████████▌",
            "best   ORDER BY (b, c)  41%  █████████████",
            "The queries read 1.6× less of the table: 41% on average instead of 67%.",
            "Of the 3 queries: 2 read less, 1 reads more (q3).",
            "On disk these rows take 10 B today and 13 B under the best ordering (+30%).",
            "q1  WHERE b = 1   100%  →  2.0%  50× less",
            "q3  WHERE a = 1   1.0%  →  100%  100× more  projection candidate",
            "← today",
            "← no key",
            "2  (a)        67%  ████████         10 B  100%  100%  1.0%  ← today",
            "ranking  read: share of the table's rows the queries read, averaged over the queries",
            "not listed: 1 ordering that reads",
            "CREATE TABLE d.t_chordin AS d.t",
            "ALTER TABLE d.t_chordin ADD PROJECTION by_a (SELECT * ORDER BY a);",
            "With it the queries would read about 7.7% of the table on average.",
        ] {
            assert!(
                text.contains(expected),
                "missing {:?} in:\n{}",
                expected,
                text
            );
        }
        assert!(!text.contains("(b, c, a)"), "{}", text);

        // When the table with the projection was built, the report gives its figures.
        let mut built = outcome.clone();
        let mut trial = built.trials[3].clone();
        trial.queries[2].read_rows = 10;
        trial.bytes_on_disk = 23;
        built.projection_check = Some(crate::run::ProjectionCheck {
            projections: vec![vec!["a".to_string()]],
            trial,
        });
        let text = render(&built, 10, Style { color: false }).unwrap();
        for expected in [
            "chordin built that table to check. With the projection the queries read 7.7% of the table",
            "average (q3 1.0%), and these rows take 23 B on disk instead of 13 B.",
        ] {
            assert!(text.contains(expected), "missing {:?} in:\n{}", expected, text);
        }
        assert!(!text.contains("separate trials"), "{}", text);

        // The same run on a sample: its sizes are not those of the full table.
        let mut sampled = outcome.clone();
        sampled.run.table_rows = Some(sampled.total_rows * 20);
        let text = render(&sampled, 10, Style { color: false }).unwrap();
        assert!(
            text.contains(
                "On disk the sample takes 10 B today and 13 B under the best ordering (+30%)."
            ),
            "{}",
            text
        );
        assert!(
            text.contains("size can change by more or less than this."),
            "{}",
            text
        );

        let colored = render(&outcome, 10, Style { color: true }).unwrap();
        assert!(
            colored.contains("\x1b[1;32m1.6× less\x1b[0m"),
            "{}",
            colored
        );
    }

    #[test]
    fn report_for_a_table_that_is_fine_as_it_is() {
        let outcome = crate::report::tests::outcome(
            &["SELECT count() FROM d.t WHERE a = 1"],
            &[
                (&["a"], &[10], 10),
                (&[], &[1000], 12),
                (&["b"], &[1000], 11),
            ],
        );
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(
            text.contains("None of the other 2 orderings reads less"),
            "{}",
            text
        );
        assert!(text.contains("1 query  ·  3 orderings tried"), "{}", text);
        assert!(!text.contains("best "), "{}", text);
        assert!(!text.contains("\nnext\n"), "{}", text);

        // One other ordering, and none: the sentence counts them.
        let mut two = outcome.clone();
        two.trials.truncate(2);
        let text = render(&two, 10, Style { color: false }).unwrap();
        assert!(
            text.contains("The other ordering reads no less of the table than the one"),
            "{}",
            text
        );
        let mut one = outcome.clone();
        one.trials.truncate(1);
        let text = render(&one, 10, Style { color: false }).unwrap();
        assert!(text.contains("1 query  ·  1 ordering tried"), "{}", text);
        assert!(text.contains("No other ordering was tried."), "{}", text);
    }

    #[test]
    fn says_which_queries_no_ordering_changes() {
        let queries = [
            "SELECT count() FROM d.t",
            "SELECT count() FROM d.t WHERE b = 1",
            "SELECT sum(c) FROM d.t",
            "SELECT count() FROM d.t WHERE a = 1",
        ];
        let better = crate::report::tests::outcome(
            &queries,
            &[
                (&["a"], &[1, 1000, 1000, 500], 10),
                (&[], &[1, 1000, 1000, 1000], 10),
                (&["b"], &[1, 10, 1000, 1000], 10),
            ],
        );
        let text = render(&better, 10, Style { color: false }).unwrap();
        for expected in [
            "2 of the 4 queries read about the same under every ordering tried (q1, q3). The others read",
            "51% of the table on average instead of 75%.",
            "q3  SELECT sum(c) FROM d.t    100%  →   100%  same under every ordering",
        ] {
            assert!(text.contains(expected), "missing {:?} in:\n{}", expected, text);
        }

        let fine = crate::report::tests::outcome(
            &queries,
            &[
                (&["a"], &[1, 1000, 1000, 10], 10),
                (&[], &[1, 1000, 1000, 1000], 10),
            ],
        );
        let text = render(&fine, 10, Style { color: false }).unwrap();
        for expected in [
            "3 of the 4 queries read about the same under every ordering tried (q1–q3). The other one",
            "reads 1.0% of the table.",
            "q2  WHERE b = 1               100%  same under every ordering",
        ] {
            assert!(text.contains(expected), "missing {:?} in:\n{}", expected, text);
        }
    }

    #[test]
    fn names_only_the_projections_of_the_table() {
        let mut outcome = crate::report::tests::outcome(
            &[
                "SELECT sum(c) FROM d.t",
                "SELECT count() FROM d.t WHERE b = 1",
            ],
            &[(&["a"], &[1, 10], 10), (&[], &[1, 10], 10)],
        );
        outcome.table.projections = vec![crate::schema::Projection {
            name: "by_b".to_string(),
            query: "SELECT * ORDER BY b".to_string(),
        }];
        for trial in &mut outcome.trials {
            trial.queries[0].projections = vec!["_statistics_projection".to_string()];
            trial.queries[1].projections = vec!["by_b".to_string()];
        }
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(text.contains("from projection by_b"), "{}", text);
        assert!(!text.contains("_statistics_projection"), "{}", text);
    }

    #[test]
    fn a_small_gain_is_shown_with_both_figures() {
        // (b) reads 93% against the 96% of today: less than the 1.05× that counts as less.
        let outcome = crate::report::tests::outcome(
            &["SELECT count() FROM d.t WHERE b = 1"],
            &[
                (&["a"], &[960], 10),
                (&[], &[1000], 10),
                (&["b"], &[930], 9),
            ],
        );
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(
            text.contains(
                "The queries read about as much of the table as today, 93% on average instead of 96%, in a\n  smaller table."
            ),
            "{}",
            text
        );
        assert!(text.contains("1,000 rows  ·  1 query"), "{}", text);
    }

    #[test]
    fn figures_that_print_the_same_are_not_set_against_each_other() {
        // (b) reads a little less than today's (a): 6.3% against 6.7%. Over the one query
        // an ordering changes, both print as 13%, and the two tables are the same size.
        let outcome = crate::report::tests::outcome(
            &[
                "SELECT 1 FROM d.t LIMIT 0",
                "SELECT count() FROM d.t WHERE b = 1",
            ],
            &[
                (&["a"], &[0, 134], 10),
                (&[], &[0, 1000], 10),
                (&["b"], &[0, 126], 10),
            ],
        );
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        for expected in [
            "best   ORDER BY (b)",
            "(q1). The other one reads\n  13% of the table.\n",
            "On disk these rows take 10 B today and 10 B under the best ordering.",
        ] {
            assert!(
                text.contains(expected),
                "missing {:?} in:\n{}",
                expected,
                text
            );
        }
        assert!(!text.contains("instead of 13%"), "{}", text);
        assert!(!text.contains("0%)"), "{}", text);
    }

    #[test]
    fn says_which_queries_took_longer_without_reading_more() {
        let mut outcome = crate::report::tests::outcome(
            &[
                "SELECT count() FROM d.t WHERE b = 1",
                "SELECT a, row_number() OVER (PARTITION BY a ORDER BY c) FROM d.t",
                "SELECT a, max(c) OVER (PARTITION BY a) FROM d.t",
            ],
            &[
                (&["a"], &[1000, 1000, 1000], 10),
                (&["b"], &[10, 1000, 1000], 10),
            ],
        );
        let times = |outcome: &mut Outcome, trial: usize, ms: [u64; 3]| {
            for (metric, ms) in outcome.trials[trial].queries.iter_mut().zip(ms) {
                metric.duration_ms = ms;
            }
        };
        times(&mut outcome, 0, [120, 110, 90]);
        times(&mut outcome, 1, [3, 450, 95]);
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        let expected = "  q2 reads no more rows under the best ordering, and took 450 ms in the trial against 110 ms\n  under today's. A sort or a window that follows today's key is work the rows read do not\n  show: time this query first.\n";
        assert!(text.contains(expected), "{}", text);

        times(&mut outcome, 1, [3, 450, 1200]);
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        let expected = "  q2 and q3 read no more rows under the best ordering, and took 1,650 ms in the trial against\n  200 ms under today's.";
        assert!(text.contains(expected), "{}", text);
        assert!(text.contains("time these queries first."), "{}", text);

        // Times that differ by less say nothing.
        times(&mut outcome, 1, [3, 150, 95]);
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(!text.contains("no more rows"), "{}", text);
    }

    #[test]
    fn escape_sequences_in_the_inputs_are_not_printed() {
        let mut outcome = crate::report::tests::outcome(
            &["SELECT count() FROM d.t WHERE b = '\x1b[8mhidden\x1b[0m'"],
            &[(&["a"], &[1000], 10), (&["b\x1b]0;title\x07"], &[10], 10)],
        );
        outcome.table.name = "t\x1b[2J".to_string();
        outcome
            .notes
            .push("a note\x1b[1A\rover the line above".to_string());
        let text = render(&outcome, 10, Style { color: false }).unwrap();
        assert!(
            !text.contains(['\x1b', '\x07', '\r']),
            "control characters in:\n{:?}",
            text
        );
        assert!(
            text.contains("ORDER BY (b\u{fffd}]0;title\u{fffd})"),
            "{}",
            text
        );
        // With color on, the only escape sequences are the report's own.
        let colored = render(&outcome, 10, Style { color: true }).unwrap();
        let own = ["1", "2", "31", "32", "33", "36", "1;32", "0"];
        for piece in colored.split('\x1b').skip(1) {
            let code = piece.strip_prefix('[').and_then(|p| p.split_once('m'));
            assert!(
                code.is_some_and(|(c, _)| own.contains(&c)),
                "foreign escape sequence before {:?}",
                piece
            );
        }
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(shorten("WHERE a = 1 AND b = 2", 12), "WHERE a = 1…");
        assert_eq!(shorten("WHERE a = 1", 11), "WHERE a = 1");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(width("town"), 4);
        assert_eq!(width("都市"), 4);
        assert_eq!(width("ｶﾅ"), 2);
        assert_eq!(width("WHERE `都市` = '東京'"), 21);
        let rows = vec![
            vec![plain("q1"), plain("WHERE `都市` = 1"), plain("8%")],
            vec![plain("q2"), plain("WHERE town = 12"), plain("12%")],
        ];
        // The percentages end in the same column on a terminal.
        assert_eq!(
            render_table(&rows, &[0, 1], "", Style { color: false }),
            "q1  WHERE `都市` = 1   8%\nq2  WHERE town = 12   12%\n"
        );
        // Ten columns: four wide characters, one narrow one, and the ellipsis.
        assert_eq!(shorten("都市都市都市", 10), "都市都市…");
        assert_eq!(wrap("都市 都市 town", 9), ["都市 都市", "town"]);
    }
}
