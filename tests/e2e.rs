//! End-to-end runs against a real `clickhouse` binary. Each test returns early, with a line
//! on stderr, when there is none on the machine.

use std::path::{Path, PathBuf};
use std::process::Command;

use chordin::run::{try_orderings, Outcome, TryOptions};
use chordin::text::Style;
use chordin::{record, report, text};

fn clickhouse() -> Option<PathBuf> {
    let bin = PathBuf::from(
        std::env::var("CHORDIN_CLICKHOUSE").unwrap_or_else(|_| "clickhouse".to_string()),
    );
    let runs = Command::new(&bin)
        .args(["local", "--version"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !runs {
        eprintln!("skipped: no clickhouse binary (set CHORDIN_CLICKHOUSE)");
    }
    runs.then_some(bin)
}

struct Fixture {
    dir: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    /// A scratch directory with 300,000 rows in `sample.parquet`. `tenant` and `day` are
    /// spread evenly and in no particular order.
    fn new(name: &str, bin: PathBuf) -> Fixture {
        let dir = std::env::temp_dir().join(format!("chordin-e2e-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sample = dir.join("sample.parquet");
        let generate = format!(
            "INSERT INTO FUNCTION file('{}', 'Parquet') \
             SELECT number AS id, \
                    toUInt32(cityHash64(number) % 500) AS tenant, \
                    toDate('2024-01-01') + toUInt16(cityHash64(number, 1) % 365) AS day, \
                    ['view', 'click', 'buy', 'refund', 'login'][number % 5 + 1] AS kind, \
                    number / 7 AS value \
             FROM numbers(300000)",
            sample.display()
        );
        let out = Command::new(&bin)
            .arg("local")
            .arg("--path")
            .arg(dir.join("generate"))
            .arg("--query")
            .arg(&generate)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "could not generate the sample: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Fixture { dir, bin }
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn try_orderings(&self, schema: &Path, queries: &Path, table_rows: Option<u64>) -> Outcome {
        let opts = TryOptions {
            schema: schema.to_path_buf(),
            data: self.dir.join("sample.parquet"),
            queries: queries.to_path_buf(),
            table: None,
            columns: Vec::new(),
            depth: 3,
            max_trials: 400,
            runs: 1,
            table_rows,
            work_dir: Some(self.dir.join("work")),
            keep: false,
            clickhouse: self.bin.clone(),
            quiet: true,
        };
        try_orderings(&opts).unwrap()
    }
}

impl Fixture {
    /// Creates the table of `schema` in a fresh database, loads the sample and runs
    /// `statements` against it.
    fn check_statements(&self, schema: &Path, statements: &[String]) {
        let ddl = std::fs::read_to_string(schema).unwrap().replace(
            "SharedMergeTree('/clickhouse/tables/{uuid}/{shard}', '{replica}')",
            "MergeTree",
        );
        let create = ddl.split(";\n").nth(1).unwrap();
        let script = format!(
            "CREATE DATABASE shop;\n{};\nINSERT INTO shop.events SELECT * FROM file('{}');\n{}\n\
             SELECT throwIf(count() != 300000) FROM shop.events_chordin FORMAT Null;\n",
            create,
            self.dir.join("sample.parquet").display(),
            statements.join("\n")
        );
        let file = self.write("check.sql", &script);
        let out = Command::new(&self.bin)
            .arg("local")
            .arg("--path")
            .arg(self.dir.join("check"))
            .arg("--queries-file")
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "the suggested statements do not run:\n{}\n{}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const QUERIES: &str = "\
SELECT count(), sum(value) FROM shop.events WHERE tenant = 42;
-- weight: 3
SELECT kind, avg(value) FROM shop.events
WHERE tenant = 7 AND day >= '2024-06-01' AND day < '2024-07-01' GROUP BY kind;
INSERT INTO shop.events SELECT * FROM shop.events;
";

#[test]
fn finds_the_filter_column() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("merge-tree", bin);
    let schema = fixture.write(
        "schema.sql",
        "CREATE DATABASE IF NOT EXISTS shop;\n\
         CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = SharedMergeTree('/clickhouse/tables/{uuid}/{shard}', '{replica}') ORDER BY id;\n\
         INSERT INTO shop.events SELECT 1, 1, today(), 'never runs', 1;\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    let outcome = fixture.try_orderings(&schema, &queries, None);

    assert_eq!(outcome.table.engine, "MergeTree");
    assert_eq!(outcome.current, ["id"]);
    assert_eq!(outcome.total_rows, 300_000);
    // The INSERT in the queries file is not part of the workload.
    assert_eq!(outcome.queries.len(), 2);
    assert_eq!(outcome.queries[1].weight, 3.0);
    assert!(outcome.notes.iter().any(|n| n.contains("not a SELECT")));

    let order = report::ranking(&outcome);
    let best = &outcome.trials[order[0]];
    assert_eq!(best.key[0], "tenant", "best ordering: {:?}", best.key);
    let best_share = report::score(best, &outcome.queries, outcome.total_rows);
    assert!(best_share < 0.1, "best ordering reads {}", best_share);

    // ORDER BY id cannot skip anything for a filter on tenant.
    let current = outcome
        .trials
        .iter()
        .find(|t| t.key == outcome.current)
        .unwrap();
    let current_share = report::score(current, &outcome.queries, outcome.total_rows);
    assert!(
        current_share > 0.99,
        "current ordering reads {}",
        current_share
    );
    // Every trial holds the same rows.
    assert!(outcome.trials.iter().all(|t| t.rows == 300_000));
    // (tenant, day) and (day, tenant) were both tried.
    assert!(outcome.trials.iter().any(|t| t.key == ["tenant", "day"]));
    assert!(outcome.trials.iter().any(|t| t.key == ["day", "tenant"]));

    let report = text::render(&outcome, 5, Style { color: false }).unwrap();
    assert!(report.contains("today  ORDER BY (id)"), "{}", report);
    assert!(report.contains("best   ORDER BY (tenant"), "{}", report);
    assert!(
        report.contains("CREATE TABLE shop.events_chordin AS shop.events"),
        "{}",
        report
    );

    let written = record::write(&outcome).unwrap();
    let json: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(json["trials"][0]["order_by"][0], "tenant");
    assert_eq!(
        json["trials"].as_array().unwrap().len(),
        outcome.trials.len()
    );
    assert_eq!(json["summary"]["current"]["order_by"][0], "id");
    assert_eq!(json["run"]["sample_rows"], 300_000);
    assert!(json["run"]["clickhouse"]
        .as_str()
        .unwrap()
        .contains("ClickHouse"));

    // The record is enough to print the same report again. The second line is left out
    // of the comparison: it has the run time, which the record keeps to the hundredth.
    let again = record::read(&written).unwrap();
    let reprinted = text::render(&again, 5, Style { color: false }).unwrap();
    let body = |text: &str| text.lines().skip(2).collect::<Vec<_>>().join("\n");
    assert_eq!(body(&reprinted), body(&report));
    assert_eq!(reprinted.lines().next(), report.lines().next());

    // The rebuild statements in the report run as they are printed.
    let rebuild: Vec<String> = json["summary"]["rebuild_sql"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    fixture.check_statements(&schema, &rebuild);
}

#[test]
fn replacing_merge_tree_keeps_its_key_columns() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("replacing", bin);
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = ReplacingMergeTree ORDER BY (id, tenant);\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    let outcome = fixture.try_orderings(&schema, &queries, None);

    // Only the two orders of the existing key columns: adding or dropping one would change
    // which rows ReplacingMergeTree treats as duplicates.
    let mut keys: Vec<Vec<String>> = outcome.trials.iter().map(|t| t.key.clone()).collect();
    keys.sort();
    assert_eq!(keys, [vec!["id", "tenant"], vec!["tenant", "id"]]);
    assert!(outcome.trials.iter().all(|t| t.rows == 300_000));
    let order = report::ranking(&outcome);
    assert_eq!(outcome.trials[order[0]].key, ["tenant", "id"]);
}

#[test]
fn shrinks_granules_when_the_data_is_a_sample() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("sample", bin);
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = MergeTree ORDER BY id;\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    // The 300,000 rows stand for a table of 3,000,000: granules go from 8192 rows to 819.
    let outcome = fixture.try_orderings(&schema, &queries, Some(3_000_000));
    assert!(
        outcome
            .notes
            .iter()
            .any(|n| n.contains("granules hold 819 rows instead of 8192")),
        "{:?}",
        outcome.notes
    );

    // A tenant has about 600 rows. With 8192-row granules the best ordering cannot read
    // less than one granule, 2.7% of the sample; with 819-row granules it reads under 1%.
    let order = report::ranking(&outcome);
    let best = &outcome.trials[order[0]];
    assert_eq!(best.key[0], "tenant", "best ordering: {:?}", best.key);
    let best_share = report::score(best, &outcome.queries, outcome.total_rows);
    assert!(best_share < 0.01, "best ordering reads {}", best_share);
}
