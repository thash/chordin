//! End-to-end runs against a real `clickhouse` binary. Each test returns early, with a line
//! on stderr, when there is none on the machine.

use std::path::{Path, PathBuf};
use std::process::Command;

use chordin::run::{try_orderings, Outcome, TryOptions};
use chordin::text::Style;
use chordin::{record, report, text};

fn clickhouse() -> Option<PathBuf> {
    let bin = PathBuf::from("clickhouse");
    let runs = Command::new(&bin)
        .args(["local", "--version"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !runs {
        eprintln!("skipped: no clickhouse binary on PATH");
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
        try_orderings(&self.options(schema, queries, table_rows)).unwrap()
    }

    fn options(&self, schema: &Path, queries: &Path, table_rows: Option<u64>) -> TryOptions {
        TryOptions {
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
        }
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
    // q3 stops once it has five rows; q4 has a LIMIT and still reads every row it selected.
    let queries = fixture.write(
        "queries.sql",
        &format!(
            "{}SELECT * FROM shop.events WHERE kind = 'buy' LIMIT 5;\n\
             SELECT tenant, count() FROM shop.events GROUP BY tenant ORDER BY count() DESC LIMIT 3;\n",
            QUERIES
        ),
    );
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
    let stops: Vec<&String> = outcome
        .notes
        .iter()
        .filter(|n| n.contains("before reading all the rows the index selected"))
        .collect();
    // Five rows of one kind in ten come early under any ordering: q3 stops under both.
    assert_eq!(stops.len(), 2, "{:?}", outcome.notes);
    assert!(
        stops[0].starts_with("q3 stops at its LIMIT under today's ordering,")
            && stops[0].contains("by up to 10×")
            && stops[0].contains("the best ordering looks better for it than it is")
            && stops[0].contains(". The other queries read "),
        "{}",
        stops[0]
    );
    assert!(
        stops[1].starts_with("q3 stops at its LIMIT under the best ordering,")
            && stops[1].ends_with("the best ordering looks worse for it than it is"),
        "{}",
        stops[1]
    );

    // A tenant has about 600 rows. With 8192-row granules the best ordering cannot read
    // less than one granule, 2.7% of the sample; with 819-row granules it reads under 1%.
    let order = report::ranking(&outcome);
    let best = &outcome.trials[order[0]];
    assert_eq!(best.key[0], "tenant", "best ordering: {:?}", best.key);
    for metric in &best.queries[..2] {
        let share = metric.read_rows as f64 / outcome.total_rows as f64;
        assert!(share < 0.01, "a query by tenant reads {}", share);
    }
}

const PLAIN_SCHEMA: &str = "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
     ENGINE = MergeTree ORDER BY id;\n";

#[test]
fn works_in_a_directory_of_its_own() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("work-dir", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    let queries = fixture.write("queries.sql", QUERIES);

    // The directory given as --work-dir holds files with the names chordin uses itself.
    let work = fixture.dir.join("work");
    std::fs::create_dir_all(work.join("schema")).unwrap();
    std::fs::create_dir_all(work.join("t0001")).unwrap();
    let mine = [
        work.join("schema.sql"),
        work.join("schema").join("mine.txt"),
        work.join("t0001").join("mine.txt"),
        work.join("t0002.sql"),
        work.join("clickhouse-local.xml"),
    ];
    for file in &mine {
        std::fs::write(file, "mine").unwrap();
    }

    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    assert!(outcome.work_dir.is_none());
    for file in &mine {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "mine", "{:?}", file);
    }
    // Nothing of the run is left next to them.
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 5);

    // With --keep the run's directory stays: a new one, for this user only.
    opts.keep = true;
    let kept = try_orderings(&opts).unwrap().work_dir.unwrap();
    assert_eq!(kept.parent(), Some(work.as_path()));
    assert!(kept.join("t0001").is_dir(), "{:?}", kept);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

#[test]
fn grows_the_search_when_it_cannot_try_everything() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("grow", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    let queries = fixture.write(
        "queries.sql",
        "SELECT count() FROM shop.events WHERE tenant = 42 AND day = '2024-03-01' AND kind = 'buy';\n\
         SELECT count() FROM shop.events WHERE kind = 'refund' AND day = '2024-03-01';\n\
         SELECT sum(value) FROM shop.events;\n",
    );
    // tenant, day and kind give 6 pairs and 6 triples. Eight trials are not enough for
    // all twelve, so the pairs start from the best single column and the triples from the
    // best pairs.
    let mut opts = fixture.options(&schema, &queries, None);
    opts.max_trials = 8;
    let outcome = try_orderings(&opts).unwrap();
    let of_length = |n: usize| outcome.trials.iter().filter(|t| t.key.len() == n).count();
    assert_eq!((of_length(2), of_length(3)), (4, 4), "{:?}", outcome.notes);
    assert!(
        outcome.notes.iter().any(|n| n
            .contains("3 columns give 12 orderings of 2 to 3 columns, more than --max-trials 8")
            && n.contains(
                "the best 2 of 1 column gave 4 of 2, the best 4 of 2 columns gave 4 of 3"
            )),
        "{:?}",
        outcome.notes
    );
    // The query without a filter reads the whole table whatever the order.
    let a = report::analyze(&outcome).unwrap();
    assert_eq!(a.unaffected, [2]);
    let written = record::write(&outcome).unwrap();
    let json: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(json["summary"]["unaffected_queries"][0], "q3");
}

#[test]
fn a_partition_per_day_loads_in_one_insert() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("partitions", bin);
    // 365 partitions: more than an INSERT block may touch by default.
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = MergeTree PARTITION BY day ORDER BY id;\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    // One part per day in every trial, and no merge was needed to get there.
    assert_eq!(outcome.trials.len(), 3);
    assert!(outcome
        .trials
        .iter()
        .all(|t| t.rows == 300_000 && t.parts == 365));
}

#[test]
fn says_when_a_query_reads_the_table_more_than_once() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("twice", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    // q1 scans the table in the subquery and again outside it. q2 reads it once.
    let queries = fixture.write(
        "queries.sql",
        "SELECT count() FROM shop.events WHERE value > (SELECT avg(value) FROM shop.events WHERE kind != 'buy');\n\
         SELECT count(), sum(value) FROM shop.events WHERE tenant = 42;\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    let twice: Vec<&String> = outcome
        .notes
        .iter()
        .filter(|n| n.contains("more than once"))
        .collect();
    assert_eq!(twice.len(), 1, "{:?}", outcome.notes);
    assert!(
        twice[0].starts_with("q1 reads some rows more than once"),
        "{}",
        twice[0]
    );
    let no_key = outcome.trials.iter().find(|t| t.key.is_empty()).unwrap();
    assert_eq!(no_key.queries[0].read_rows, 600_000);
}

#[test]
fn reads_a_statement_that_names_what_only_a_server_has() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("server-parts", bin);
    // A cluster, a storage policy and a volume this machine does not have, saved the way
    // `clickhouse client -q "SHOW CREATE TABLE ..."` prints it: on one line.
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events ON CLUSTER prod\\n(\\n    `id` UInt64,\\n    `tenant` UInt32,\\n    `day` Date,\\n    `kind` LowCardinality(String),\\n    `value` Float64\\n)\\nENGINE = MergeTree\\nORDER BY id\\nTTL day + toIntervalYear(100) TO VOLUME \\'cold\\'\\nSETTINGS storage_policy = \\'hot_cold\\', index_granularity = 4096\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    assert_eq!(outcome.current, ["id"]);
    assert_eq!(outcome.table.settings, ["index_granularity = 4096"]);
    assert!(outcome.table.clauses.ttl);
    assert_eq!(outcome.table.clauses.settings, ["storage_policy"]);
    for expected in [
        "line breaks written out as \\n",
        "ON CLUSTER is left out of the statement",
        "the storage policy of the table is left out",
        "TTL is not carried over to the trial tables",
    ] {
        assert!(
            outcome.notes.iter().any(|n| n.contains(expected)),
            "no note with {:?} in {:?}",
            expected,
            outcome.notes
        );
    }
}

#[test]
fn the_rebuild_statement_runs_on_a_table_with_a_primary_key_clause() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("primary-key", bin);
    // A table written with PRIMARY KEY and no ORDER BY, a TTL and a setting of its own.
    let schema = fixture.write(
        "schema.sql",
        "CREATE DATABASE IF NOT EXISTS shop;\n\
         CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = MergeTree PRIMARY KEY (id, day) TTL day + INTERVAL 100 YEAR\n\
         SETTINGS ttl_only_drop_parts = 1;\n",
    );
    let queries = fixture.write("queries.sql", QUERIES);
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    assert_eq!(outcome.current, ["id", "day"]);
    assert!(outcome.table.clauses.primary_key);
    assert!(outcome.table.clauses.ttl);
    assert_eq!(outcome.table.clauses.settings, ["ttl_only_drop_parts"]);

    let a = report::analyze(&outcome).unwrap();
    assert_eq!(outcome.trials[a.best].key, ["tenant"]);
    let rebuild = report::copy_sql(&outcome.table, &outcome.trials[a.best].key);
    assert!(
        rebuild[0].ends_with("ENGINE = MergeTree PRIMARY KEY (tenant) ORDER BY (tenant);"),
        "{}",
        rebuild[0]
    );
    // Without the PRIMARY KEY in the statement, ClickHouse refuses it: "Primary key must
    // be a prefix of the sorting key".
    fixture.check_statements(&schema, &rebuild);

    let report = text::render(&outcome, 5, Style { color: false }).unwrap();
    assert!(
        report.contains(
            "The copy is a table to time queries on: it leaves out the TTL and the setting\n  ttl_only_drop_parts of the table.\n"
        ),
        "{}",
        report
    );
    // The record keeps what the statement and the sentence are made from.
    let again = record::read(&record::write(&outcome).unwrap()).unwrap();
    assert_eq!(again.table.clauses, outcome.table.clauses);
}

#[test]
fn measures_a_query_that_brings_its_own_log_comment() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("log-comment", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    // Dashboards and dbt label their queries this way. q3 does not parse, and q4 fails.
    let queries = fixture.write(
        "queries.sql",
        "SELECT count() FROM shop.events WHERE tenant = 42 SETTINGS log_comment = 'panel-12';\n\
         SELECT count() FROM shop.events WHERE tenant = 7;\n\
         SELECT count( FROM shop.events;\n\
         SELECT count() FROM shop.nowhere SETTINGS log_comment = 'panel-13';\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = try_orderings(&opts).unwrap();
    // The two queries that fail under today's ordering leave the workload.
    assert_eq!(outcome.queries.len(), 2, "{:?}", outcome.notes);
    assert!(outcome.queries[0].sql.contains("panel-12"));
    let by_tenant = outcome.trials.iter().find(|t| t.key == ["tenant"]).unwrap();
    let no_key = outcome.trials.iter().find(|t| t.key.is_empty()).unwrap();
    for trial in [by_tenant, no_key] {
        assert!(trial.queries.iter().all(|q| q.error.is_none()));
    }
    // Both read one granule of the table sorted by tenant, and all of it without a key.
    assert_eq!(by_tenant.queries[0].read_rows, 8192);
    assert_eq!(by_tenant.queries[1].read_rows, 8192);
    assert_eq!(no_key.queries[0].read_rows, 300_000);
    let left_out: Vec<&String> = outcome
        .notes
        .iter()
        .filter(|n| n.contains("left out of the workload"))
        .collect();
    assert_eq!(left_out.len(), 2, "{:?}", outcome.notes);
    assert!(left_out[0].contains("did not run"), "{}", left_out[0]);
    assert!(left_out[1].contains("nowhere"), "{}", left_out[1]);
}

/// Two queries by tenant and one lookup by id. The best ordering starts with `tenant` and
/// leaves the lookup reading the whole table: a projection candidate.
const LOOKUP_QUERIES: &str = "\
SELECT count(), sum(value) FROM shop.events WHERE tenant = 42;
SELECT kind, avg(value) FROM shop.events WHERE tenant = 7 GROUP BY kind;
SELECT value FROM shop.events WHERE id = 123456";

#[test]
fn builds_the_projection_it_proposes() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("projection", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    let queries = fixture.write("queries.sql", &format!("{};\n", LOOKUP_QUERIES));
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string(), "id".to_string()];
    let outcome = try_orderings(&opts).unwrap();

    let a = report::analyze(&outcome).unwrap();
    let best = &outcome.trials[a.best];
    assert_eq!(best.key, ["tenant"]);
    // The table was built once more, ordered by tenant with a projection ordered by id,
    // and the lookup read a granule or two of the projection.
    let check = outcome
        .projection_check
        .as_ref()
        .expect("no projection check");
    assert_eq!(check.projections, [["id"]]);
    assert_eq!(check.trial.key, ["tenant"]);
    assert_eq!(check.trial.rows, 300_000);
    assert_eq!(a.hints.len(), 1, "{:?}", outcome.notes);
    assert_eq!(a.hints[0].query, "q3");
    let with = a.hints[0].read_share_with_projection.unwrap();
    assert!(with < 0.1, "q3 reads {} with the projection", with);
    assert!(a.projections_measured);
    assert!(a.bytes_with_projections.unwrap() > best.bytes_on_disk);
    // The other two queries read what they read without the projection.
    for i in 0..2 {
        assert_eq!(check.trial.queries[i].read_rows, best.queries[i].read_rows);
    }

    let report = text::render(&outcome, 5, Style { color: false }).unwrap();
    assert!(
        report.contains("chordin built that table to check."),
        "{}",
        report
    );
    assert!(!report.contains("separate trials"), "{}", report);
    let written = record::write(&outcome).unwrap();
    let json: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(json["projection_trial"]["projections"][0][0], "id");
    let again = record::read(&written).unwrap();
    assert_eq!(record::write(&again).unwrap(), written);
}

#[test]
fn drops_a_projection_clickhouse_does_not_use() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("unused", bin);
    let schema = fixture.write("schema.sql", PLAIN_SCHEMA);
    // The lookup sorts by the leading column of the best ordering. ClickHouse 26.11 then
    // reads the table in key order and leaves the projection alone. Whichever way a
    // version decides, the report must say what was measured.
    let queries = fixture.write(
        "queries.sql",
        &format!("{} ORDER BY tenant DESC;\n", LOOKUP_QUERIES),
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string(), "id".to_string()];
    let outcome = try_orderings(&opts).unwrap();

    let a = report::analyze(&outcome).unwrap();
    let check = outcome
        .projection_check
        .as_ref()
        .expect("no projection check");
    let with = check.trial.queries[2].read_rows as f64 / 300_000.0;
    let dropped = outcome
        .notes
        .iter()
        .any(|n| n.starts_with("q3: a projection sorted by (id) was built"));
    let report = text::render(&outcome, 5, Style { color: false }).unwrap();
    if with > 0.25 {
        assert!(a.hints.is_empty(), "{:?}", a.hints);
        assert!(dropped, "{:?}", outcome.notes);
        assert!(!report.contains("ADD PROJECTION"), "{}", report);
        assert_eq!(a.with_projections, None);
    } else {
        assert_eq!(a.hints.len(), 1);
        assert!(!dropped, "{:?}", outcome.notes);
        assert!(report.contains("ADD PROJECTION by_id"), "{}", report);
    }
    assert!(!report.contains("separate trials"), "{}", report);
}

#[test]
fn says_when_the_key_sorts_descending() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("descending", bin);
    let queries = fixture.write("queries.sql", QUERIES);
    let note = |outcome: &Outcome| outcome.notes.iter().any(|n| n.contains("(DESC)"));

    // ClickHouse prints this key as `tuple(tenant, day DESC)` in engine_full.
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64)\n\
         ENGINE = MergeTree ORDER BY (tenant, day DESC) SETTINGS allow_experimental_reverse_key = 1;\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.depth = 1;
    let outcome = try_orderings(&opts).unwrap();
    assert_eq!(outcome.current, ["tenant", "day"]);
    assert!(note(&outcome), "{:?}", outcome.notes);

    // A column called `desc` at the end of the key is a column.
    let schema = fixture.write(
        "plain.sql",
        "CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64, `desc` UInt8)\n\
         ENGINE = MergeTree ORDER BY (tenant, `desc`);\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.depth = 1;
    let outcome = try_orderings(&opts).unwrap();
    assert_eq!(outcome.current, ["tenant", "desc"]);
    assert!(!note(&outcome), "{:?}", outcome.notes);
}

#[test]
fn reads_times_as_utc_on_any_machine() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("timezone", bin.clone());
    // One row per minute for ten days, the last one at 2024-01-10 23:59 UTC.
    let ticks = fixture.dir.join("ticks.parquet");
    let out = Command::new(&bin)
        .arg("local")
        .arg("--path")
        .arg(fixture.dir.join("generate-ticks"))
        .arg("--query")
        .arg(format!(
            "INSERT INTO FUNCTION file('{}', 'Parquet') \
             SELECT number AS id, toDateTime('2024-01-01 00:00:00', 'UTC') + number * 60 AS at \
             FROM numbers(14400)",
            ticks.display()
        ))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let schema = fixture.write(
        "ticks.sql",
        "CREATE TABLE shop.ticks (id UInt64, at DateTime) ENGINE = MergeTree ORDER BY at \
         SETTINGS index_granularity = 60;\n",
    );
    // The last three hours of the ten days, when the text is read as UTC. Read as Tokyo
    // time it would mean nine hours earlier, and the query would read twelve hours.
    let queries = fixture.write(
        "ticks-queries.sql",
        "SELECT sum(id) FROM shop.ticks WHERE at >= '2024-01-10 21:00:00';\n",
    );
    let share_on_a_machine_in = |zone: &str| {
        let run = Command::new(env!("CARGO_BIN_EXE_chordin"))
            .env("TZ", zone)
            .arg("try")
            .arg("--schema")
            .arg(&schema)
            .arg("--data")
            .arg(&ticks)
            .arg("--queries")
            .arg(&queries)
            .arg("--clickhouse-path")
            .arg(&bin)
            .arg("--work-dir")
            .arg(fixture.dir.join(format!("work-{}", zone.replace('/', "-"))))
            .args(["--json", "--quiet"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let record: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        record["summary"]["current"]["read_share"].as_f64().unwrap()
    };
    let utc = share_on_a_machine_in("UTC");
    let tokyo = share_on_a_machine_in("Asia/Tokyo");
    assert!(utc < 0.02, "the query reads {}", utc);
    assert_eq!(utc, tokyo);
}

#[test]
fn keeps_the_projections_of_the_table() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("carried", bin);
    let schema = fixture.write(
        "schema.sql",
        "CREATE DATABASE IF NOT EXISTS shop;\n\
         CREATE TABLE shop.events (\n\
             id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64,\n\
             INDEX `value filter` value TYPE bloom_filter(0.001) GRANULARITY 1,\n\
             PROJECTION by_id (SELECT * ORDER BY id),\n\
             PROJECTION `per-kind` (SELECT kind, count(), sum(value) GROUP BY kind)\n\
         ) ENGINE = SharedMergeTree('/clickhouse/tables/{uuid}/{shard}', '{replica}') ORDER BY day;\n",
    );
    // q1 is the one the sorting key decides. q2 is a lookup the projection by_id answers
    // and q3 the aggregation the projection per-kind holds: neither needs the sorting key.
    // q4 is a lookup the skip index would narrow down, and the trial tables have no skip
    // indexes.
    let queries = fixture.write(
        "queries.sql",
        "SELECT count(), sum(value) FROM shop.events WHERE tenant = 42;\n\
         SELECT * FROM shop.events WHERE id = 123456;\n\
         SELECT kind, count(), sum(value) FROM shop.events GROUP BY kind;\n\
         SELECT count() FROM shop.events WHERE value = 1000;\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string(), "day".to_string()];
    let outcome = try_orderings(&opts).unwrap();

    let names = |list: &[String]| list.join(",");
    assert_eq!(outcome.table.projections.len(), 2);
    assert_eq!(outcome.table.projections[0].name, "by_id");
    assert_eq!(outcome.table.projections[1].name, "per-kind");
    assert!(
        outcome.notes.iter().any(|n| n
            == "every trial table is built with the table's projections by_id and per-kind, as the real table is"),
        "{:?}",
        outcome.notes
    );
    assert!(
        outcome
            .notes
            .iter()
            .any(|n| n.starts_with("1 skip index(es) not carried over")),
        "{:?}",
        outcome.notes
    );
    assert!(!outcome
        .notes
        .iter()
        .any(|n| n.contains("projection(s) not")));

    assert!(outcome.trials.len() >= 5, "{} trials", outcome.trials.len());
    for trial in &outcome.trials {
        let read: Vec<u64> = trial.queries.iter().map(|q| q.read_rows).collect();
        // Whatever the sorting key is: the lookup reads a granule or two of by_id and the
        // aggregation the five rows of per-kind.
        assert_eq!(
            names(&trial.queries[1].projections),
            "by_id",
            "{:?}",
            trial.key
        );
        assert!(read[1] <= 2 * 8192, "{:?}: q2 read {}", trial.key, read[1]);
        assert_eq!(
            names(&trial.queries[2].projections),
            "per-kind",
            "{:?}",
            trial.key
        );
        assert!(read[2] <= 5, "{:?}: q3 read {}", trial.key, read[2]);
        assert!(trial.queries[3].projections.is_empty(), "{:?}", trial.key);
        assert_eq!(read[3], 300_000, "{:?}", trial.key);
        assert_eq!(trial.rows, 300_000);
    }
    // The sorting key still decides q1.
    let a = report::analyze(&outcome).unwrap();
    assert_eq!(outcome.trials[a.best].key[0], "tenant");
    assert_eq!(outcome.trials[a.current].queries[0].read_rows, 300_000);
    assert!(outcome.trials[a.best].queries[0].read_rows < 30_000);
    assert_eq!(a.unaffected, [1, 2, 3]);
    assert!(a.hints.is_empty(), "{:?}", a.hints);

    let report = text::render(&outcome, 5, Style { color: false }).unwrap();
    assert!(report.contains("from projection by_id"), "{}", report);
    assert!(report.contains("from projection per-kind"), "{}", report);

    let written = record::write(&outcome).unwrap();
    let json: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(json["table"]["projections"][1]["name"], "per-kind");
    assert_eq!(json["trials"][0]["read_from_projections"][1][0], "by_id");
    assert_eq!(
        json["trials"][0]["read_from_projections"][0]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        json["summary"]["queries"][2]["best_reads_projections"][0],
        "per-kind"
    );
    let again = record::read(&written).unwrap();
    assert_eq!(record::write(&again).unwrap(), written);

    // The copy the report suggests has the projections and the index of the table.
    let mut statements: Vec<String> = json["summary"]["rebuild_sql"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    statements.push(
        "SELECT throwIf(count() != 2) FROM system.projections \
         WHERE database = 'shop' AND table = 'events_chordin' FORMAT Null;\n\
         SELECT throwIf(count() != 1) FROM system.data_skipping_indices \
         WHERE database = 'shop' AND table = 'events_chordin' FORMAT Null;"
            .to_string(),
    );
    fixture.check_statements(&schema, &statements);
}

#[test]
fn leaves_out_a_projection_that_points_into_the_table() {
    let Some(bin) = clickhouse() else { return };
    let fixture = Fixture::new("pointer", bin);
    let schema = fixture.write(
        "schema.sql",
        "CREATE TABLE shop.events (\n\
             id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64,\n\
             PROJECTION by_id (SELECT * ORDER BY id),\n\
             PROJECTION id_offsets (SELECT _part_offset ORDER BY id)\n\
         ) ENGINE = MergeTree ORDER BY day;\n",
    );
    let queries = fixture.write(
        "queries.sql",
        "SELECT count(), sum(value) FROM shop.events WHERE tenant = 42;\n\
         SELECT * FROM shop.events WHERE id = 123456;\n",
    );
    let mut opts = fixture.options(&schema, &queries, None);
    opts.columns = vec!["tenant".to_string()];
    let outcome = match try_orderings(&opts) {
        Ok(outcome) => outcome,
        // Builds from before a projection could keep _part_offset.
        Err(error) if format!("{:#}", error).contains("does not run on clickhouse-local") => {
            eprintln!("skipped: this clickhouse has no _part_offset in projections");
            return;
        }
        Err(error) => panic!("{:#}", error),
    };
    let kept: Vec<&str> = outcome
        .table
        .projections
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(kept, ["by_id"]);
    // A projection chordin proposes must not get the name of either.
    assert_eq!(outcome.table.clauses.pointer_projections, ["id_offsets"]);
    assert_eq!(outcome.table.projection_names(), ["by_id", "id_offsets"]);
    for expected in [
        "projection id_offsets not carried over to the trial tables: it keeps _part_offset",
        "every trial table is built with the table's projection by_id, as the real table is",
    ] {
        assert!(
            outcome.notes.iter().any(|n| n.starts_with(expected)),
            "missing {:?} in {:?}",
            expected,
            outcome.notes
        );
    }
    for trial in &outcome.trials {
        assert_eq!(trial.queries[1].projections, ["by_id"], "{:?}", trial.key);
    }
}
