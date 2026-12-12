//! Which orderings to try.

/// Every ordered selection of exactly `len` of the given expressions.
pub fn permutations(atoms: &[String], len: usize) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if len == 0 || len > atoms.len() {
        return out;
    }
    let mut picked = Vec::with_capacity(len);
    extend(atoms, len, &mut picked, &mut out);
    out
}

fn extend(atoms: &[String], len: usize, picked: &mut Vec<usize>, out: &mut Vec<Vec<String>>) {
    if picked.len() == len {
        out.push(picked.iter().map(|&i| atoms[i].clone()).collect());
        return;
    }
    for i in 0..atoms.len() {
        if picked.contains(&i) {
            continue;
        }
        picked.push(i);
        extend(atoms, len, picked, out);
        picked.pop();
    }
}

/// Number of ordered selections of `len` out of `n`: n! / (n - len)!.
pub fn count(n: usize, len: usize) -> u64 {
    if len > n {
        return 0;
    }
    ((n - len + 1)..=n).fold(1u64, |acc, x| acc.saturating_mul(x as u64))
}

/// Number of orderings of length `from..=to` over `n` expressions.
pub fn count_range(n: usize, from: usize, to: usize) -> u64 {
    (from..=to).fold(0u64, |acc, len| acc.saturating_add(count(n, len)))
}

/// True when the key has an expression that is computed only from columns standing before
/// it: `toDate(ts)` after `ts`. Rows that agree on those columns agree on the expression,
/// so it changes nothing about the order of the rows, and the table is the one the key
/// without it gives.
///
/// `sources` lists, for each expression among the candidates, the columns it is computed
/// from.
pub fn has_idle_expression(key: &[String], sources: &[(String, Vec<String>)]) -> bool {
    key.iter().enumerate().any(|(at, expr)| {
        sources.iter().any(|(candidate, columns)| {
            candidate == expr
                && !columns.is_empty()
                && columns.iter().all(|c| key[..at].contains(c))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn enumerates_in_input_order() {
        let all = permutations(&atoms(&["a", "b", "c"]), 2);
        assert_eq!(all.len(), 6);
        assert_eq!(all[0], ["a", "b"]);
        assert_eq!(all[5], ["c", "b"]);
        assert!(permutations(&atoms(&["a"]), 2).is_empty());
    }

    #[test]
    fn an_expression_after_its_columns_adds_nothing() {
        let sources = vec![
            ("toDate(ts)".to_string(), atoms(&["ts"])),
            ("a + b".to_string(), atoms(&["a", "b"])),
        ];
        let idle = |key: &[&str]| has_idle_expression(&atoms(key), &sources);
        assert!(idle(&["ts", "toDate(ts)"]));
        assert!(idle(&["ts", "kind", "toDate(ts)"]));
        assert!(idle(&["b", "a", "a + b"]));
        // The day first and the timestamp after it is the usual way to write such a key.
        assert!(!idle(&["toDate(ts)", "ts"]));
        assert!(!idle(&["a", "a + b", "b"]));
        assert!(!idle(&["kind", "toDate(ts)"]));
    }

    #[test]
    fn counts_match_enumeration() {
        assert_eq!(count(6, 3), 120);
        assert_eq!(count(4, 4), 24);
        assert_eq!(count(3, 0), 1);
        assert_eq!(count_range(6, 2, 3), 30 + 120);
        assert_eq!(
            permutations(&atoms(&["a", "b", "c", "d"]), 3).len() as u64,
            count(4, 3)
        );
    }
}
