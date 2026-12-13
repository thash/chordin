//! Text-level helpers for ClickHouse SQL.
//!
//! chordin has no SQL parser on purpose. Whatever needs a real understanding of a statement
//! (column types, key expressions, whether a query is valid) is asked of clickhouse-local.
//! The helpers here only need to know where string literals, quoted identifiers and comments
//! are, so that a `;` or a keyword inside them is not mistaken for SQL.

use anyhow::{anyhow, bail, Result};

/// Marks each byte of `sql` that is plain SQL: not inside a string literal, a quoted
/// identifier or a comment. The quote characters themselves are not plain SQL.
pub fn code_mask(sql: &str) -> Vec<bool> {
    let b = sql.as_bytes();
    let mut mask = vec![false; b.len()];
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' && i + 1 < b.len() {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        if i + 1 < b.len() && b[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            // `# comment` and `#!comment`, as in MySQL.
            b'#' if i + 1 < b.len() && (b[i + 1] == b' ' || b[i + 1] == b'!') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            // A heredoc: `$tag$ any text $tag$`, the tag possibly empty.
            b'$' if i == 0 || !is_word_byte(b[i - 1]) => {
                let mut close = i + 1;
                while close < b.len() && is_word_byte(b[close]) {
                    close += 1;
                }
                if close < b.len() && b[close] == b'$' {
                    let tag = &b[i..=close];
                    i = match find_bytes(b, tag, close + 1) {
                        Some(end) => end + tag.len(),
                        None => b.len(),
                    };
                } else {
                    mask[i] = true;
                    i += 1;
                }
            }
            _ => {
                mask[i] = true;
                i += 1;
            }
        }
    }
    mask
}

/// The text as it is safe to print on a terminal: control characters, which is what escape
/// sequences are made of, become `\u{fffd}`. Line breaks stay and a tab becomes a space.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => c,
            '\t' => ' ',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Splits a script on semicolons that are plain SQL. Statements keep their leading comments;
/// pieces with nothing but whitespace and comments are dropped.
pub fn split_statements(script: &str) -> Vec<String> {
    let mask = code_mask(script);
    let b = script.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..b.len() {
        if mask[i] && b[i] == b';' {
            push_statement(&mut out, &script[start..i]);
            start = i + 1;
        }
    }
    push_statement(&mut out, &script[start..]);
    out
}

fn push_statement(out: &mut Vec<String>, piece: &str) {
    if leading_code_offset(piece) < piece.len() {
        out.push(piece.trim().to_string());
    }
}

/// Offset of the first byte that is neither whitespace nor part of a leading comment.
/// Equal to `stmt.len()` when there is no such byte.
pub fn leading_code_offset(stmt: &str) -> usize {
    let mask = code_mask(stmt);
    let b = stmt.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if !mask[i] && (b[i] == b'-' || b[i] == b'/' || b[i] == b'#') {
            // inside a comment: skip to the next plain byte
            while i < b.len() && !mask[i] {
                i += 1;
            }
        } else {
            return i;
        }
    }
    b.len()
}

/// True when the statement, after its leading comments, starts with `keyword`.
pub fn starts_with_keyword(stmt: &str, keyword: &str) -> bool {
    let code = &stmt.as_bytes()[leading_code_offset(stmt)..];
    let k = keyword.as_bytes();
    code.len() >= k.len()
        && code[..k.len()].eq_ignore_ascii_case(k)
        && (code.len() == k.len() || !is_word_byte(code[k.len()]))
}

/// Position of `keyword` where it is plain SQL and outside every bracket.
pub fn find_keyword(sql: &str, keyword: &str) -> Option<usize> {
    let mask = code_mask(sql);
    find_keyword_masked(sql, &mask, keyword)
}

fn find_keyword_masked(sql: &str, mask: &[bool], keyword: &str) -> Option<usize> {
    find_keywords_from(sql, mask, keyword, 0).first().copied()
}

/// Every position of `keyword` from byte `from` on, where it is plain SQL and outside every
/// bracket that opens after `from`.
fn find_keywords_from(sql: &str, mask: &[bool], keyword: &str, from: usize) -> Vec<usize> {
    let b = sql.as_bytes();
    let k = keyword.as_bytes();
    let mut depth = 0i32;
    let mut found = Vec::new();
    for i in from..b.len() {
        if !mask[i] {
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0
            && i + k.len() <= b.len()
            && b[i..i + k.len()].eq_ignore_ascii_case(k)
            && mask[i..i + k.len()].iter().all(|m| *m)
            && (i == 0 || !is_word_byte(b[i - 1]))
            && (i + k.len() == b.len() || !is_word_byte(b[i + k.len()]))
        {
            found.push(i);
        }
    }
    found
}

/// Position of the words `first second` where they are plain SQL and outside every
/// bracket, with any white space between the two.
pub fn find_keyword_pair(sql: &str, first: &str, second: &str) -> Option<usize> {
    let mask = code_mask(sql);
    let b = sql.as_bytes();
    find_keywords_from(sql, &mask, first, 0)
        .into_iter()
        .find(|&at| keyword_at(b, &mask, skip_ws(b, at + first.len()), second))
}

/// True when `word` stands in `sql` as plain SQL outside every bracket: a `LIMIT` of the
/// query itself, not one of a subquery.
pub fn has_word_outside_brackets(sql: &str, word: &str) -> bool {
    !find_keywords_from(sql, &code_mask(sql), word, 0).is_empty()
}

/// Words of a table's clauses that an operand follows.
const BEFORE_OPERAND: [&str; 19] = [
    "BY", "KEY", "WHERE", "AND", "OR", "NOT", "IN", "LIKE", "ILIKE", "BETWEEN", "IS", "DIV", "MOD",
    "SET", "TTL", "SETTINGS", "WHEN", "THEN", "ELSE",
];

/// Words that stand in front of their operand.
const PREFIX: [&str; 3] = ["NOT", "INTERVAL", "DISTINCT"];

/// Words that are an operator after `NOT`: `a NOT IN b`.
const AFTER_NOT: [&str; 4] = ["IN", "LIKE", "ILIKE", "BETWEEN"];

/// Position of the clause `keyword` (`SETTINGS`, `TTL`, `COMMENT`) among the clauses of a
/// table: the text `system.tables` has in `engine_full`, or a CREATE TABLE statement from
/// the end of its ENGINE clause on. A column can have the same name: `ORDER BY settings
/// SETTINGS index_granularity = 1024`, `ORDER BY ts TTL ttl + toIntervalDay(1)`,
/// `TTL d DELETE WHERE ttl > 0`. Read from the left, the word is a column where an
/// expression wants its next operand (after `BY`, an operator, a comma, `WHERE`, the
/// clause keyword itself), and the clause where an operand has just ended. The last
/// clause is returned. `CASE ... END` is one operand with all it holds; a column called
/// `case`, which ClickHouse prints without quotes, has no `END` after it.
pub fn find_table_clause(clauses: &str, keyword: &str) -> Option<usize> {
    let mask = code_mask(clauses);
    let b = clauses.as_bytes();
    let mut clause = None;
    let mut wants_operand = false;
    let mut after_not = false;
    let mut i = 0;
    while i < b.len() {
        if !mask[i] {
            // A string or a quoted name is an operand. A comment changes nothing.
            let comment = matches!(b[i], b'-' | b'/' | b'#');
            while i < b.len() && !mask[i] {
                i += 1;
            }
            wants_operand &= comment;
        } else if matches!(b[i], b'(' | b'[' | b'{') {
            // Brackets with all they hold: an operand, or the arguments of one.
            let mut depth = 0i32;
            while i < b.len() {
                if mask[i] {
                    match b[i] {
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => depth -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            wants_operand = false;
        } else if is_word_byte(b[i]) {
            let start = i;
            while i < b.len() && mask[i] && is_word_byte(b[i]) {
                i += 1;
            }
            let word = &clauses[start..i];
            let one_of = |list: &[&str]| list.iter().any(|k| word.eq_ignore_ascii_case(k));
            let was_after_not = std::mem::replace(&mut after_not, false);
            if wants_operand && word.eq_ignore_ascii_case("CASE") {
                // The expression up to its END, or a column of that name.
                if let Some(end) = find_keywords_from(clauses, &mask, "END", i).first() {
                    i = end + "END".len();
                }
                wants_operand = false;
            } else if !word.eq_ignore_ascii_case(keyword) {
                wants_operand = if wants_operand {
                    one_of(&PREFIX) || (was_after_not && one_of(&AFTER_NOT))
                } else {
                    one_of(&BEFORE_OPERAND)
                };
                after_not = word.eq_ignore_ascii_case("NOT");
            } else if wants_operand {
                wants_operand = false;
            } else {
                clause = Some(start);
                wants_operand = true;
            }
        } else {
            if !b[i].is_ascii_whitespace() {
                wants_operand = !matches!(b[i], b')' | b']' | b'}');
            }
            i += 1;
        }
    }
    clause
}

fn matching_paren(b: &[u8], mask: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for i in open..b.len() {
        if !mask[i] {
            continue;
        }
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits on `sep` where it is plain SQL and outside every bracket. Pieces are trimmed.
pub fn split_top_level(s: &str, sep: u8) -> Vec<String> {
    let mask = code_mask(s);
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for i in 0..b.len() {
        if !mask[i] {
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(s[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() || !out.is_empty() {
        out.push(last.to_string());
    }
    out
}

/// Turns a key as `system.tables` prints it (`a, toDate(b)`, `(a, b)`, `a`, `tuple()`)
/// into its list of expressions.
pub fn parse_key_list(expr: &str) -> Vec<String> {
    let mut e = expr.trim();
    let compact: String = e.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() || compact.eq_ignore_ascii_case("tuple()") {
        return Vec::new();
    }
    let mask = code_mask(e);
    if e.starts_with('(') && matching_paren(e.as_bytes(), &mask, 0) == Some(e.len() - 1) {
        e = e[1..e.len() - 1].trim();
    }
    split_top_level(e, b',')
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect()
}

/// The `ENGINE = Name(args)` part of a CREATE TABLE statement.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineClause {
    /// Byte range of the whole clause in the statement.
    pub start: usize,
    pub end: usize,
    pub name: String,
    pub args: Vec<String>,
}

pub fn find_engine(ddl: &str) -> Option<EngineClause> {
    let mask = code_mask(ddl);
    let b = ddl.as_bytes();
    // A table or a database can be called `engine`: the clause comes after the name.
    let from = table_name_span(ddl).map_or(0, |(_, _, end)| end);
    let start = find_keywords_from(ddl, &mask, "ENGINE", from)
        .first()
        .copied()?;
    let mut i = skip_ws(b, start + "ENGINE".len());
    if i < b.len() && b[i] == b'=' {
        i = skip_ws(b, i + 1);
    }
    let name_start = i;
    while i < b.len() && is_word_byte(b[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = ddl[name_start..i].to_string();
    let mut end = i;
    let mut args = Vec::new();
    let open = skip_ws(b, i);
    if open < b.len() && b[open] == b'(' {
        let close = matching_paren(b, &mask, open)?;
        args = split_top_level(&ddl[open + 1..close], b',')
            .into_iter()
            .filter(|a| !a.is_empty())
            .collect();
        end = close + 1;
    }
    Some(EngineClause {
        start,
        end,
        name,
        args,
    })
}

/// Maps a Cloud or replicated engine to the plain engine clickhouse-local can create.
/// `SharedReplacingMergeTree('/clickhouse/tables/{uuid}/{shard}', '{replica}', ver)`
/// becomes `ReplacingMergeTree` with the argument `ver`.
pub fn localize_engine(name: &str, args: &[String]) -> (String, Vec<String>) {
    for prefix in ["Shared", "Replicated"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.ends_with("MergeTree") {
                // SHOW CREATE TABLE prints the Keeper path and the replica name first.
                let coordinates =
                    args.len() >= 2 && args[0].starts_with('\'') && args[1].starts_with('\'');
                let skip = if coordinates { 2 } else { 0 };
                return (rest.to_string(), args[skip..].to_vec());
            }
        }
    }
    (name.to_string(), args.to_vec())
}

pub fn render_engine(name: &str, args: &[String]) -> String {
    if args.is_empty() {
        name.to_string()
    } else {
        format!("{}({})", name, args.join(", "))
    }
}

/// Rewrites the ENGINE clause of a CREATE TABLE statement so that it can be created locally.
pub fn rewrite_engine(ddl: &str) -> Result<String> {
    let clause = find_engine(ddl)
        .ok_or_else(|| anyhow!("no ENGINE clause found in the CREATE TABLE statement"))?;
    let (name, args) = localize_engine(&clause.name, &clause.args);
    if !name.ends_with("MergeTree") {
        bail!(
            "engine {} is not in the MergeTree family, so it has no ORDER BY to tune",
            clause.name
        );
    }
    Ok(format!(
        "{}ENGINE = {}{}",
        &ddl[..clause.start],
        render_engine(&name, &args),
        &ddl[clause.end..]
    ))
}

/// Whether a statement on one line is the output of a format that escapes its text
/// (`clickhouse client -q "SHOW CREATE TABLE t"`): it has a backslash where plain SQL has
/// none, outside every string and quoted name. A statement written on one line by hand
/// can have `'\n'` in it, and stays as it is.
pub fn is_escaped_output(text: &str) -> bool {
    let mask = code_mask(text);
    // Up to the first backslash nothing is escaped, so the mask is right up to there.
    text.find('\\').is_some_and(|at| mask[at])
}

/// Text as it was before the TSV format escaped it: `\n` becomes a line break, `\'` a quote.
pub fn unescape_tsv(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some(other @ ('\'' | '\\')) => out.push(other),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The CREATE TABLE statement without its `ON CLUSTER name`. None when it has none.
pub fn without_on_cluster(ddl: &str) -> Option<String> {
    let mask = code_mask(ddl);
    let b = ddl.as_bytes();
    let from = table_name_span(ddl)?.2;
    let on = find_keywords_from(ddl, &mask, "ON", from)
        .into_iter()
        .find(|&on| keyword_at(b, &mask, skip_ws(b, on + 2), "CLUSTER"))?;
    let name = skip_ws(b, skip_ws(b, on + 2) + "CLUSTER".len());
    let end = if b.get(name) == Some(&b'\'') {
        // A name written as a string ends where plain SQL starts again.
        (name + 1..b.len()).find(|&i| mask[i]).unwrap_or(b.len())
    } else {
        read_ident(ddl, name)?.1
    };
    Some(format!("{}{}", ddl[..on].trim_end(), &ddl[end..]))
}

/// The first word of each clause a table can have after its ENGINE. ClickHouse prints
/// them in one order and takes them in any.
const TABLE_CLAUSES: [&str; 7] = [
    "PARTITION",
    "PRIMARY",
    "ORDER",
    "SAMPLE",
    "TTL",
    "SETTINGS",
    "COMMENT",
];

/// The byte range of a clause of the table (`SETTINGS`, `TTL`) in a CREATE TABLE statement:
/// from its keyword to the next clause, or to the end of the statement.
fn table_clause_range(ddl: &str, keyword: &str) -> Option<(usize, usize)> {
    let engine = find_engine(ddl)?;
    let rest = &ddl[engine.end..];
    let start = find_table_clause(rest, keyword)?;
    let end = TABLE_CLAUSES
        .iter()
        .filter(|k| !k.eq_ignore_ascii_case(keyword))
        .filter_map(|k| find_table_clause(rest, k))
        .filter(|&at| at > start)
        .min()
        .unwrap_or(rest.len());
    Some((engine.end + start, engine.end + end))
}

/// `text` without its comments. Strings and quoted names stay as they are.
fn without_comments(text: &str) -> String {
    let mask = code_mask(text);
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if mask[i] {
            out.push(b[i]);
            i += 1;
        } else if matches!(b[i], b'-' | b'/' | b'#') {
            while i < b.len() && !mask[i] {
                i += 1;
            }
            out.push(b' ');
        } else {
            // A string or a quoted name, up to where plain SQL starts again.
            while i < b.len() && !mask[i] {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The CREATE TABLE statement without the table settings called `names`. None when it has
/// none of them.
pub fn without_settings(ddl: &str, names: &[&str]) -> Option<String> {
    let (start, end) = table_clause_range(ddl, "SETTINGS")?;
    // Without the comments between them: one in front of a name would hide the name, and
    // one at the end of a line would take the next setting with it once they are joined.
    let items: Vec<String> = split_top_level(&ddl[start + "SETTINGS".len()..end], b',')
        .iter()
        .map(|item| without_comments(item))
        .collect();
    let kept: Vec<&String> = items
        .iter()
        .filter(|item| !names.contains(&item.split('=').next().unwrap_or("").trim()))
        .collect();
    if kept.len() == items.len() {
        return None;
    }
    let settings = if kept.is_empty() {
        String::new()
    } else {
        let list: Vec<&str> = kept.iter().map(|s| s.as_str()).collect();
        format!("SETTINGS {} ", list.join(", "))
    };
    Some(
        format!("{}{}{}", &ddl[..start], settings, &ddl[end..])
            .trim_end()
            .to_string(),
    )
}

/// The CREATE TABLE statement without the TTL clause of the table. None when it has none.
/// A TTL of a column is part of the column and stays.
pub fn without_table_ttl(ddl: &str) -> Option<String> {
    let (start, end) = table_clause_range(ddl, "TTL")?;
    Some(
        format!("{}{}", &ddl[..start], &ddl[end..])
            .trim_end()
            .to_string(),
    )
}

fn read_ident(s: &str, i: usize) -> Option<(String, usize)> {
    let b = s.as_bytes();
    if i >= b.len() {
        return None;
    }
    if b[i] == b'`' || b[i] == b'"' {
        let q = b[i];
        let mut j = i + 1;
        let mut out = Vec::new();
        while j < b.len() {
            if b[j] == b'\\' && j + 1 < b.len() {
                out.push(b[j + 1]);
                j += 2;
                continue;
            }
            if b[j] == q {
                return Some((String::from_utf8_lossy(&out).into_owned(), j + 1));
            }
            out.push(b[j]);
            j += 1;
        }
        None
    } else {
        let mut j = i;
        while j < b.len() && is_word_byte(b[j]) {
            j += 1;
        }
        if j == i {
            None
        } else {
            Some((s[i..j].to_string(), j))
        }
    }
}

/// The last name of `a.b.c`, where each name may be quoted: `per-kind` for
/// ``shop.events.`per-kind` ``. The text as it is when it does not read as dotted names.
pub fn last_name(dotted: &str) -> String {
    let b = dotted.as_bytes();
    let mut i = 0;
    loop {
        let Some((name, next)) = read_ident(dotted, i) else {
            return dotted.to_string();
        };
        if next == b.len() {
            return name;
        }
        if b[next] != b'.' {
            return dotted.to_string();
        }
        i = next + 1;
    }
}

/// `(database, table)` of a CREATE TABLE statement, or None for any other statement.
pub fn parse_table_name(stmt: &str) -> Option<(Option<String>, String)> {
    table_name_span(stmt).map(|(database, table, _)| (database, table))
}

/// The name of the table a CREATE TABLE statement creates, and the byte where the name ends.
fn table_name_span(stmt: &str) -> Option<(Option<String>, String, usize)> {
    let b = stmt.as_bytes();
    let mut i = leading_code_offset(stmt);
    let mut saw_create = false;
    let mut saw_table = false;
    loop {
        i = skip_ws(b, i);
        let start = i;
        while i < b.len() && is_word_byte(b[i]) {
            i += 1;
        }
        let word = stmt[start..i].to_ascii_uppercase();
        match word.as_str() {
            "CREATE" if !saw_create => saw_create = true,
            "TABLE" if saw_create && !saw_table => saw_table = true,
            "OR" | "REPLACE" | "TEMPORARY" if saw_create && !saw_table => {}
            "IF" | "NOT" | "EXISTS" if saw_table => {}
            _ => {
                i = start;
                break;
            }
        }
    }
    if !saw_table {
        return None;
    }
    let (first, next) = read_ident(stmt, i)?;
    let dot = skip_ws(b, next);
    if dot < b.len() && b[dot] == b'.' {
        let (second, end) = read_ident(stmt, skip_ws(b, dot + 1))?;
        Some((Some(first), second, end))
    } else {
        Some((None, first, next))
    }
}

/// `(database, table)` of a table as typed on a command line: `events`, `db.events`, or
/// either part in backticks. None when something else follows the name.
pub fn parse_table_ref(text: &str) -> Option<(Option<String>, String)> {
    let b = text.as_bytes();
    let (first, next) = read_ident(text, skip_ws(b, 0))?;
    let after = skip_ws(b, next);
    if after == b.len() {
        return Some((None, first));
    }
    if b[after] != b'.' {
        return None;
    }
    let (second, end) = read_ident(text, skip_ws(b, after + 1))?;
    (skip_ws(b, end) == b.len()).then_some((Some(first), second))
}

fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// True when `ident` appears in `sql` as an identifier (bare or quoted), not inside a string
/// literal or a comment. A cheap stand-in for "the query uses this column".
pub fn mentions(sql: &str, ident: &str) -> bool {
    let mask = code_mask(sql);
    let b = sql.as_bytes();
    let k = ident.as_bytes();
    let mut from = 0;
    while let Some(pos) = find_bytes(b, k, from) {
        let end = pos + k.len();
        let bare = mask[pos]
            && (pos == 0 || !is_word_byte(b[pos - 1]))
            && (end == b.len() || !is_word_byte(b[end]));
        let quoted = pos > 0
            && end < b.len()
            && (b[pos - 1] == b'`' || b[pos - 1] == b'"')
            && b[end] == b[pos - 1];
        if bare || quoted {
            return true;
        }
        from = pos + 1;
    }
    false
}

/// The filter of the outermost query (`WHERE ...` or `PREWHERE ...` up to the next clause)
/// on one line, for showing a query in a table. None when the query has no such clause.
pub fn filter_clause(sql: &str) -> Option<String> {
    let mask = code_mask(sql);
    let start = ["PREWHERE", "WHERE"]
        .iter()
        .filter_map(|k| find_keyword_masked(sql, &mask, k))
        .min()?;
    Some(squeeze(&sql[start..clause_end(sql, &mask, start)]))
}

/// The first WHERE or PREWHERE clause of a subquery, for a statement that filters nowhere
/// else: `SELECT avg(c) FROM (SELECT count() AS c FROM t WHERE a = 1 GROUP BY b)`.
pub fn subquery_filter_clause(sql: &str) -> Option<String> {
    let mask = code_mask(sql);
    let b = sql.as_bytes();
    let start = (0..b.len()).find(|&i| {
        mask[i]
            && (i == 0 || !is_word_byte(b[i - 1]))
            && ["PREWHERE", "WHERE"]
                .iter()
                .any(|k| keyword_at(b, &mask, i, k))
    })?;
    Some(squeeze(&sql[start..clause_end(sql, &mask, start)]))
}

/// The statement on one line: every run of whitespace becomes a space.
pub fn squeeze(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn keyword_at(b: &[u8], mask: &[bool], i: usize, keyword: &str) -> bool {
    let k = keyword.as_bytes();
    i + k.len() <= b.len()
        && mask[i..i + k.len()].iter().all(|m| *m)
        && b[i..i + k.len()].eq_ignore_ascii_case(k)
        && (i + k.len() == b.len() || !is_word_byte(b[i + k.len()]))
}

/// Where the clause starting at `start` ends: at the next clause of the same SELECT, or at
/// the bracket that closes the subquery it is in.
fn clause_end(sql: &str, mask: &[bool], start: usize) -> usize {
    const NEXT_CLAUSE: [&str; 11] = [
        "GROUP",
        "ORDER",
        "LIMIT",
        "HAVING",
        "QUALIFY",
        "WINDOW",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "SETTINGS",
        "FORMAT",
    ];
    let b = sql.as_bytes();
    let mut depth = 0i32;
    for i in start..b.len() {
        if !mask[i] {
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth < 0 {
                    return i;
                }
            }
            _ => {}
        }
        if depth == 0
            && i > start
            && !is_word_byte(b[i - 1])
            && NEXT_CLAUSE.iter().any(|k| keyword_at(b, mask, i, k))
            && !is_operand(b, mask, i)
        {
            return i;
        }
    }
    b.len()
}

/// Whether the word at `at` is a value in an expression and not the start of a clause: a
/// column called `format` or `limit`, as in `WHERE format = 'json' AND size > limit`. Such a
/// word has an operator on one side of it.
fn is_operand(b: &[u8], mask: &[bool], at: usize) -> bool {
    let mut end = at;
    while end < b.len() && is_word_byte(b[end]) {
        end += 1;
    }
    // The nearest byte on either side that is no blank and not in a comment. A string or a
    // quoted name counts, with its quote: a comment is the text that does not end in one.
    let telling = |i: &usize| {
        if mask[*i] {
            !b[*i].is_ascii_whitespace()
        } else {
            matches!(b[*i], b'\'' | b'"' | b'`')
        }
    };
    let after = (end..b.len()).find(telling).map(|i| b[i]);
    let before = (0..at).rev().find(telling).map(|i| b[i]);
    // `LIMIT -5` is a clause, so a sign after the word says nothing.
    after.is_some_and(|c| b"=<>!,)".contains(&c))
        || before.is_some_and(|c| b"=<>!+-*/%,".contains(&c))
}

pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

/// The identifier as a person would type it: bare when that is valid, quoted otherwise.
pub fn display_ident(name: &str) -> String {
    let bare =
        !name.is_empty() && !name.as_bytes()[0].is_ascii_digit() && name.bytes().all(is_word_byte);
    if bare {
        name.to_string()
    } else {
        quote_ident(name)
    }
}

pub fn quote_str(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_of_dotted_names() {
        assert_eq!(last_name("shop.events.by_id"), "by_id");
        assert_eq!(last_name("shop.events.`per-kind`"), "per-kind");
        assert_eq!(last_name("`my db`.`t.1`.`a\\`b`"), "a`b");
        assert_eq!(last_name("by_id"), "by_id");
        assert_eq!(last_name("shop.events."), "shop.events.");
        assert_eq!(last_name("not a name"), "not a name");
        assert_eq!(last_name(""), "");
    }

    #[test]
    fn splits_on_plain_semicolons_only() {
        let script =
            "SELECT ';' AS a; -- note; still a comment\nSELECT 2 /* ; */;\n\n-- trailing\n";
        let parts = split_statements(script);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], "SELECT ';' AS a");
        assert!(parts[1].ends_with("SELECT 2 /* ; */"));
    }

    #[test]
    fn hash_comments_and_heredocs_are_not_sql() {
        // ClickHouse reads `# ` and `#!` as comments and `$tag$ ... $tag$` as a string.
        let script = "SELECT 1 # it's one; really\n; SELECT $doc$ a ; b ' $doc$ AS s; SELECT $$;$$";
        let parts = split_statements(script);
        assert_eq!(parts.len(), 3, "{:?}", parts);
        assert_eq!(parts[1], "SELECT $doc$ a ; b ' $doc$ AS s");
        assert_eq!(parts[2], "SELECT $$;$$");
        // Neither a number sign inside an expression nor a dollar inside a name starts one.
        assert_eq!(
            split_statements("SELECT a#b; SELECT x$y$z; SELECT 1").len(),
            3
        );
        let stmt = "# weight: 2\nSELECT 1";
        assert_eq!(&stmt[leading_code_offset(stmt)..], "SELECT 1");
    }

    #[test]
    fn text_for_a_terminal() {
        assert_eq!(
            printable("a\x1b[31mb\tc\nd\r"),
            "a\u{fffd}[31mb c\nd\u{fffd}"
        );
        assert_eq!(printable("東京 (a, b)"), "東京 (a, b)");
    }

    #[test]
    fn leading_comments_are_skipped() {
        let stmt = "-- weight: 3\n/* why */ SELECT 1";
        assert_eq!(&stmt[leading_code_offset(stmt)..], "SELECT 1");
        assert!(starts_with_keyword(stmt, "select"));
        assert!(!starts_with_keyword("SELECTED 1", "SELECT"));
    }

    #[test]
    fn key_lists() {
        assert_eq!(
            parse_key_list("a, toStartOfMonth(c), b"),
            ["a", "toStartOfMonth(c)", "b"]
        );
        assert_eq!(parse_key_list("(a, b)"), ["a", "b"]);
        assert_eq!(parse_key_list("(a)"), ["a"]);
        assert_eq!(parse_key_list("x"), ["x"]);
        assert_eq!(parse_key_list("(a + b) * 2, c"), ["(a + b) * 2", "c"]);
        assert!(parse_key_list("tuple()").is_empty());
        assert!(parse_key_list("").is_empty());
    }

    #[test]
    fn cloud_engine_becomes_local() {
        let ddl = "CREATE TABLE d.t (`engine` String, v UInt8) ENGINE = SharedReplacingMergeTree('/clickhouse/tables/{uuid}/{shard}', '{replica}', v) ORDER BY engine";
        let local = rewrite_engine(ddl).unwrap();
        assert_eq!(
            local,
            "CREATE TABLE d.t (`engine` String, v UInt8) ENGINE = ReplacingMergeTree(v) ORDER BY engine"
        );
        let plain = "CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY a";
        assert_eq!(rewrite_engine(plain).unwrap(), plain);
        let shared = "CREATE TABLE t (a UInt8) ENGINE=SharedMergeTree ORDER BY a";
        assert_eq!(
            rewrite_engine(shared).unwrap(),
            "CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY a"
        );
        assert!(rewrite_engine("CREATE TABLE t (a UInt8) ENGINE = Log").is_err());
    }

    #[test]
    fn engine_of_engine_full() {
        let clause =
            find_engine("ENGINE = ReplacingMergeTree(ver) PARTITION BY toYear(c) ORDER BY (b, a)")
                .unwrap();
        assert_eq!(clause.name, "ReplacingMergeTree");
        assert_eq!(clause.args, ["ver"]);
    }

    #[test]
    fn engine_of_a_table_called_engine() {
        for ddl in [
            "CREATE TABLE cars.engine (id UInt32, engine String) ENGINE = MergeTree ORDER BY id",
            "CREATE TABLE engine.parts\n(\n    `id` UInt32\n)\nENGINE = MergeTree\nORDER BY id",
            "CREATE TABLE IF NOT EXISTS engine (id UInt32) ENGINE MergeTree ORDER BY id",
            "CREATE TABLE `engine`.`engine` (id UInt32) ENGINE = MergeTree ORDER BY (engine, id)",
        ] {
            let clause = find_engine(ddl).unwrap();
            assert_eq!(clause.name, "MergeTree", "{}", ddl);
            assert!(ddl[clause.start..].starts_with("ENGINE"), "{}", ddl);
        }
    }

    #[test]
    fn puts_tsv_escapes_back() {
        assert_eq!(
            unescape_tsv(
                "CREATE TABLE t\\n(\\n    `a` String DEFAULT \\'x\\\\y\\'\\n)\\nENGINE = MergeTree"
            ),
            "CREATE TABLE t\n(\n    `a` String DEFAULT 'x\\y'\n)\nENGINE = MergeTree"
        );
        assert_eq!(unescape_tsv("a\\qb\\"), "a\\qb\\");
    }

    #[test]
    fn takes_server_only_parts_out_of_a_create_table() {
        assert_eq!(
            without_on_cluster("CREATE TABLE app.events ON CLUSTER default (id UInt32) ENGINE = MergeTree ORDER BY id")
                .as_deref(),
            Some("CREATE TABLE app.events (id UInt32) ENGINE = MergeTree ORDER BY id")
        );
        assert_eq!(
            without_on_cluster("CREATE TABLE IF NOT EXISTS t UUID 'abc' ON CLUSTER '{cluster}'\n(id UInt32) ENGINE = MergeTree ORDER BY id")
                .as_deref(),
            Some("CREATE TABLE IF NOT EXISTS t UUID 'abc'\n(id UInt32) ENGINE = MergeTree ORDER BY id")
        );
        assert_eq!(
            without_on_cluster("CREATE TABLE t (`on` UInt32, cluster UInt32) ENGINE = MergeTree ORDER BY (`on`, cluster)"),
            None
        );

        let ddl = "CREATE TABLE t (id UInt32, d Date, s String TTL d + INTERVAL 1 DAY) ENGINE = MergeTree ORDER BY id \
                   TTL d + INTERVAL 30 DAY TO VOLUME 'cold' SETTINGS storage_policy = 'hot_cold', index_granularity = 4096";
        assert_eq!(
            without_settings(ddl, &["storage_policy", "disk"]).as_deref(),
            Some("CREATE TABLE t (id UInt32, d Date, s String TTL d + INTERVAL 1 DAY) ENGINE = MergeTree ORDER BY id \
                  TTL d + INTERVAL 30 DAY TO VOLUME 'cold' SETTINGS index_granularity = 4096")
        );
        assert_eq!(
            without_table_ttl(ddl).as_deref(),
            Some("CREATE TABLE t (id UInt32, d Date, s String TTL d + INTERVAL 1 DAY) ENGINE = MergeTree ORDER BY id \
                  SETTINGS storage_policy = 'hot_cold', index_granularity = 4096")
        );
        // The only setting goes, and the keyword with it.
        assert_eq!(
            without_settings("CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id SETTINGS disk = 's3_disk'", &["storage_policy", "disk"])
                .as_deref(),
            Some("CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id")
        );
        assert_eq!(
            without_settings(
                "CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id",
                &["disk"]
            ),
            None
        );
        assert_eq!(without_settings(ddl, &["disk"]), None);
        assert_eq!(
            without_table_ttl(
                "CREATE TABLE t (id UInt32, ttl Date) ENGINE = MergeTree ORDER BY ttl"
            ),
            None
        );

        // Clauses in another order than ClickHouse prints them: the next clause ends one.
        assert_eq!(
            without_table_ttl(
                "CREATE TABLE t (id UInt32, d Date) ENGINE = MergeTree TTL d + INTERVAL 1 DAY TO DISK 'cold' \
                 ORDER BY (id, d) SETTINGS index_granularity = 1024"
            )
            .as_deref(),
            Some("CREATE TABLE t (id UInt32, d Date) ENGINE = MergeTree ORDER BY (id, d) SETTINGS index_granularity = 1024")
        );
        assert_eq!(
            without_table_ttl(
                "CREATE TABLE t (id UInt32, d Date) ENGINE = MergeTree ORDER BY id \
                 TTL d + INTERVAL 1 DAY TO VOLUME 'cold' PARTITION BY toYYYYMM(d)"
            )
            .as_deref(),
            Some("CREATE TABLE t (id UInt32, d Date) ENGINE = MergeTree ORDER BY id PARTITION BY toYYYYMM(d)")
        );
        assert_eq!(
            without_settings(
                "CREATE TABLE t (id UInt32) ENGINE = MergeTree SETTINGS storage_policy = 'p' ORDER BY id",
                &["storage_policy"]
            )
            .as_deref(),
            Some("CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id")
        );
        // Comments between the settings.
        assert_eq!(
            without_settings(
                "CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id SETTINGS index_granularity = 1024, -- tiering\n  storage_policy = 'hot_cold'",
                &["storage_policy"]
            )
            .as_deref(),
            Some("CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id SETTINGS index_granularity = 1024")
        );
        assert_eq!(
            without_settings(
                "CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id SETTINGS /* tiering */ storage_policy = 'hot_cold', index_granularity = 1024 -- rows\n, ttl_only_drop_parts = 1",
                &["storage_policy"]
            )
            .as_deref(),
            Some("CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id SETTINGS index_granularity = 1024, ttl_only_drop_parts = 1")
        );
        assert_eq!(without_comments("a = '--x' /* c */ -- d"), "a = '--x'");
    }

    #[test]
    fn keyword_pairs_and_escaped_output() {
        let pair = |sql: &str| find_keyword_pair(sql, "INTO", "OUTFILE").is_some();
        assert!(pair("SELECT 1 INTO OUTFILE 'a.tsv'"));
        assert!(pair("SELECT 1\nINTO   OUTFILE 'a.tsv'"));
        assert!(!pair("SELECT 'INTO OUTFILE' AS words"));
        assert!(!pair("INSERT INTO t SELECT 1"));

        // What `clickhouse client -q "SHOW CREATE TABLE t"` prints.
        assert!(is_escaped_output(
            "CREATE TABLE d.t\\n(\\n    `a` String DEFAULT \\'x\\'\\n)\\nENGINE = MergeTree\\nORDER BY a"
        ));
        // A statement written on one line, with escapes in its strings.
        assert!(!is_escaped_output(
            "CREATE TABLE d.t (a String DEFAULT 'it\\'s', b String DEFAULT '\\n') ENGINE = MergeTree ORDER BY a"
        ));
        assert!(!is_escaped_output(
            "CREATE TABLE d.t (a UInt8) ENGINE = MergeTree ORDER BY a"
        ));
    }

    #[test]
    fn clauses_of_engine_full() {
        let at = |text: &str, keyword: &str| {
            find_table_clause(text, keyword).map(|at| text[at..].to_string())
        };
        assert_eq!(
            at(
                "MergeTree ORDER BY (a, b) SETTINGS index_granularity = 1024",
                "SETTINGS"
            )
            .as_deref(),
            Some("SETTINGS index_granularity = 1024")
        );
        // A key column with the name of the clause.
        assert_eq!(
            at(
                "MergeTree ORDER BY settings SETTINGS index_granularity = 1024",
                "SETTINGS"
            )
            .as_deref(),
            Some("SETTINGS index_granularity = 1024")
        );
        assert_eq!(at("MergeTree ORDER BY settings", "SETTINGS"), None);
        // A key that ends in a word or a bracket that is no operator.
        for key in [
            "key",
            "by",
            "(key, by)",
            "tags['host']",
            "set",
            "`settings`",
        ] {
            let text = format!(
                "MergeTree ORDER BY {} SETTINGS index_granularity = 512",
                key
            );
            assert_eq!(
                at(&text, "SETTINGS").as_deref(),
                Some("SETTINGS index_granularity = 512"),
                "{}",
                text
            );
        }
        assert_eq!(
            at(
                "MergeTree PRIMARY KEY key ORDER BY (key, id) TTL key + 1 SETTINGS a = 1",
                "TTL"
            )
            .as_deref(),
            Some("TTL key + 1 SETTINGS a = 1")
        );
        // A column with the name of the clause, inside the clause.
        let moves = "MergeTree ORDER BY ts TTL ts + INTERVAL 30 DAY TO VOLUME 'cold', \
                     ts + INTERVAL ttl SECOND DELETE WHERE ttl > 0 AND NOT ttl = 5";
        assert_eq!(
            at(moves, "TTL").as_deref(),
            Some(&moves["MergeTree ORDER BY ts ".len()..])
        );
        assert_eq!(
            at("MergeTree PRIMARY KEY ttl ORDER BY (ttl, id)", "TTL"),
            None
        );
        assert_eq!(
            at(
                "MergeTree ORDER BY ttl SETTINGS index_granularity = 8192",
                "TTL"
            ),
            None
        );
        assert_eq!(
            at(
                "MergeTree ORDER BY ttl TTL ttl + toIntervalDay(30) SETTINGS a = 1",
                "TTL"
            )
            .as_deref(),
            Some("TTL ttl + toIntervalDay(30) SETTINGS a = 1")
        );
        assert_eq!(
            at(
                "MergeTree ORDER BY (tenant, ts) TTL ts + toIntervalDay(30)",
                "TTL"
            )
            .as_deref(),
            Some("TTL ts + toIntervalDay(30)")
        );
        assert_eq!(
            at("MergeTree ORDER BY `a b` TTL d + toIntervalDay(ttl)", "TTL").as_deref(),
            Some("TTL d + toIntervalDay(ttl)")
        );

        // A column called `case`, which ClickHouse prints without quotes.
        for text in [
            "MergeTree ORDER BY case SETTINGS index_granularity = 1024",
            "MergeTree ORDER BY ts SAMPLE BY case SETTINGS index_granularity = 1024",
            "MergeTree ORDER BY ts TTL ts + toIntervalDay(1) WHERE case SETTINGS index_granularity = 1024",
        ] {
            assert_eq!(
                at(text, "SETTINGS").as_deref(),
                Some("SETTINGS index_granularity = 1024"),
                "{}",
                text
            );
        }
        assert_eq!(
            at(
                "MergeTree ORDER BY case TTL ts + toIntervalDay(1) SETTINGS a = 1",
                "TTL"
            )
            .as_deref(),
            Some("TTL ts + toIntervalDay(1) SETTINGS a = 1")
        );
        // The expression, with a column called like the clause inside it.
        let cases = "MergeTree ORDER BY ts TTL CASE WHEN ttl > 5 THEN ts + INTERVAL ttl DAY \
                     ELSE ts + INTERVAL 2 DAY END TO DISK 'cold', \
                     CASE ttl WHEN 1 THEN ts ELSE ts + INTERVAL 1 DAY END DELETE SETTINGS a = 1";
        assert_eq!(
            at(cases, "TTL").as_deref(),
            Some(&cases["MergeTree ORDER BY ts ".len()..])
        );
        assert_eq!(at(cases, "SETTINGS").as_deref(), Some("SETTINGS a = 1"));
        // Operators that are words.
        for filter in [
            "id DIV ttl > 3",
            "id MOD ttl = 0",
            "id NOT IN ttl",
            "town NOT LIKE ttl",
            "id NOT BETWEEN ttl AND 9",
            "ttl IS NOT NULL",
        ] {
            let text = format!(
                "MergeTree ORDER BY ts TTL ts + toIntervalDay(1) WHERE {} SETTINGS a = 1",
                filter
            );
            assert_eq!(
                at(&text, "TTL").as_deref(),
                Some(&text["MergeTree ORDER BY ts ".len()..]),
                "{}",
                text
            );
            assert_eq!(at(&text, "SETTINGS").as_deref(), Some("SETTINGS a = 1"));
        }
    }

    #[test]
    fn table_names() {
        assert_eq!(
            parse_table_name("CREATE TABLE uk.uk_price_paid\n(price UInt32)"),
            Some((Some("uk".to_string()), "uk_price_paid".to_string()))
        );
        assert_eq!(
            parse_table_name("-- c\ncreate table if not exists `my db`.`t-1` (a UInt8)"),
            Some((Some("my db".to_string()), "t-1".to_string()))
        );
        assert_eq!(
            parse_table_name("CREATE OR REPLACE TABLE t (a UInt8)"),
            Some((None, "t".to_string()))
        );
        assert_eq!(parse_table_name("CREATE DATABASE IF NOT EXISTS uk"), None);
        assert_eq!(parse_table_name("INSERT INTO uk.t SELECT 1"), None);
        assert_eq!(
            parse_table_name("CREATE MATERIALIZED VIEW v AS SELECT 1"),
            None
        );
    }

    #[test]
    fn column_mentions() {
        let q = "SELECT town, count() FROM t WHERE `date` >= '2023-01-01' AND note = 'county' -- district";
        assert!(mentions(q, "town"));
        assert!(mentions(q, "date"));
        assert!(!mentions(q, "county"));
        assert!(!mentions(q, "district"));
        assert!(!mentions(q, "tow"));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a`b"), "`a\\`b`");
        assert_eq!(quote_str("it's"), "'it\\'s'");
        assert_eq!(display_ident("uk_price_paid"), "uk_price_paid");
        assert_eq!(display_ident("t-1"), "`t-1`");
        assert_eq!(display_ident("1st"), "`1st`");
    }

    #[test]
    fn filters() {
        assert_eq!(
            filter_clause(
                "SELECT town, count() FROM t\nWHERE date >= '2023-01-01'\n  AND note = 'GROUP BY'\nGROUP BY town ORDER BY 2 LIMIT 5"
            )
            .as_deref(),
            Some("WHERE date >= '2023-01-01' AND note = 'GROUP BY'")
        );
        // The WHERE of a subquery is not the filter of the query.
        assert_eq!(
            filter_clause("SELECT * FROM (SELECT * FROM t WHERE a = 1) WHERE b IN (SELECT b FROM u ORDER BY b)")
                .as_deref(),
            Some("WHERE b IN (SELECT b FROM u ORDER BY b)")
        );
        assert_eq!(filter_clause("SELECT count() FROM t"), None);
        // Columns with the name of a clause do not end the filter.
        assert_eq!(
            filter_clause(
                "SELECT 1 FROM t WHERE format = 'json' AND size > limit ORDER BY id LIMIT 5"
            )
            .as_deref(),
            Some("WHERE format = 'json' AND size > limit")
        );
        assert_eq!(
            filter_clause("SELECT 1 FROM t WHERE a = 1 LIMIT -5").as_deref(),
            Some("WHERE a = 1")
        );
        // A comment before the next clause is no operator, a string before it no comment.
        assert_eq!(
            filter_clause("SELECT 1 FROM t WHERE a = 1 /* why */ ORDER BY x").as_deref(),
            Some("WHERE a = 1 /* why */")
        );
        assert_eq!(
            filter_clause("SELECT 1 FROM t WHERE a = 'x' ORDER BY x").as_deref(),
            Some("WHERE a = 'x'")
        );
        // A statement that only filters inside its subqueries: the first of those filters.
        let nested = "SELECT avg(c) FROM (\n  SELECT count() AS c FROM t\n  WHERE a > 10 AND y = 2007\n  GROUP BY b\n) q JOIN (SELECT b FROM t WHERE y = 2007 GROUP BY b) qq USING b";
        assert_eq!(filter_clause(nested), None);
        assert_eq!(
            subquery_filter_clause(nested).as_deref(),
            Some("WHERE a > 10 AND y = 2007")
        );
        assert_eq!(
            subquery_filter_clause("SELECT a FROM (SELECT a FROM t WHERE b = 1)").as_deref(),
            Some("WHERE b = 1")
        );
        assert_eq!(subquery_filter_clause("SELECT 'WHERE' FROM t"), None);
        assert_eq!(
            squeeze("SELECT\n    a,\n    b\nFROM t"),
            "SELECT a, b FROM t"
        );
    }
}
