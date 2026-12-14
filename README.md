# chordin

Try every `ORDER BY` for a ClickHouse table on a local sample, and see which one makes your queries read the least. The name is pronounced "KOR-din".

![chordin report for the UK price paid table: the current ORDER BY reads 83% of the table, the best one 27%](docs/report.png)

Each percentage is the rows the queries read, out of the rows in the table. 100% is a full scan, and lower is better.

The image shows the report for the [UK price paid](https://clickhouse.com/docs/get-started/sample-datasets/uk-price-paid) table and six queries, and the whole report is in [docs/example.md](docs/example.md). Runs on four more public datasets, each checked against the full table, are in [docs/datasets.md](docs/datasets.md).

## Install

With [Homebrew](https://brew.sh), on an Apple Silicon Mac or on Linux:

```
brew install thash/tap/chordin
```

Without Homebrew, download the binary for your platform from the [latest release](https://github.com/thash/chordin/releases/latest) and move it to a directory on your `PATH`. For example, on a Mac with Apple Silicon:

```
curl -L https://github.com/thash/chordin/releases/latest/download/chordin-aarch64-apple-darwin.tar.gz | tar xz chordin
```

chordin runs the `clickhouse` binary. It looks for it on `PATH`, or where `--clickhouse-path` says. [Install ClickHouse](https://clickhouse.com/docs/install) if you do not have it.

### Build from source

There is no binary for Intel Macs. There, and to work on chordin itself, build it with Rust 1.87 or newer:

```
cargo install --git https://github.com/thash/chordin
```

## Inputs

### chordin try

chordin takes a table definition, a sample of the table's rows and the queries you run against it.

```
chordin try \
    --schema schema.sql \
    --data sample.parquet \
    --queries queries.sql \
    --table-rows 31791593
```

| Option | Value |
|---|---|
| `--schema FILE` | The table's `CREATE TABLE` statement. The output of `SHOW CREATE TABLE` works. |
| `--data FILE` | A sample of the table's rows: Parquet, CSV with a header, or another format `clickhouse local` knows by the file name. |
| `--queries FILE` | The `SELECT` statements to measure, separated by semicolons. `-- weight: N` before a statement makes it count N times. |
| `--table-rows N` | The number of rows in the real table, when `--data` is a sample of it. |

`chordin try --help` lists the other options. [docs/inputs.md](docs/inputs.md) shows how to take a sample that gives usable numbers.

To prepare the inputs from your ClickHouse table, use [chordin pull](#chordin-pull) below.

### chordin pull

`chordin pull` writes the three files from a running server, which it only reads. The queries are the `SELECT` statements on the table in `system.query_log`, weighted by how often they ran. To pull them from a ClickHouse Cloud service:

```
chordin pull app_db.events -- --host abc123.clickhouse.cloud --secure --login
```

The options after `--` go to `clickhouse client`, and without them it connects to localhost.

```
chordin pull my_localdb.events
```

[docs/pull.md](docs/pull.md) shows what pull runs on the server.

## How it works

1. chordin measures the current `ORDER BY` and the table with no key (`ORDER BY tuple()`).
2. It tries every column the queries mention as a single-column key.
3. It tries every ordering of two or three of the columns that made a query read less in step 2. When that is more than 400 orderings, it grows them from the best shorter ones.

For each candidate, chordin creates the table, loads the sample, runs the queries and takes `read_rows` from the query log. A candidate's score is the percentage of the table its queries read, averaged over the queries. Therefore, the same inputs give the same scores on every run.

When the best candidate leaves a query reading half the table or more and another candidate serves that query well, chordin builds the best candidate once more with a [projection](https://clickhouse.com/docs/reference/statements/alter/projection) for that query. If ClickHouse reads the query from the projection, the report prints the statements and what the queries read with it.

[docs/how-it-works.md](docs/how-it-works.md) has the details.

## Output (report)

In the report, `today` is the "current" `ORDER BY` in your schema file and `best` is the candidate that ranked first. Every percentage is rows read out of rows in the table. For one query, it is the `read_rows` that ClickHouse logs for the query, divided by the rows in the table: at 100% the query scanned the whole table, and at 5% ClickHouse skipped 95% of the rows. For an ordering, it is the average over the queries, in which `-- weight: N` counts a query N times. It counts rows, not bytes or time, and a query that goes over the table twice can exceed 100%. [docs/how-it-works.md](docs/how-it-works.md#how-it-ranks) has the scoring rules.

The report goes to stdout for humans. For agents, `--record FILE` also writes the run as JSON, and `--json` prints that JSON to stdout instead of the report. The `show` subcommand prints the report again from the JSON file:

```
chordin show run.json       # prints the report again, without running anything
jq '.summary.best, .summary.current' run.json
```

The record is the format for scripts and coding agents. [docs/record.md](docs/record.md) describes its fields.

## Limits

- chordin runs queries in `clickhouse local` with your permissions. SQL can read and write files and open network connections. Read a schema or queries file that someone else wrote before you use it.
- The ranking counts rows read, not the clock time. Time your queries on the rebuilt table before you switch.
- Without `--table-rows`, a selective query reads a larger share of the sample than it reads of the full table.
- The trial tables keep `PARTITION BY` and the projections your table has. They leave out its skip indexes, projections that keep `_part_offset`, `TTL`, `SAMPLE BY` and a `PRIMARY KEY` that is shorter than the `ORDER BY`.
- chordin is designed for the plain `MergeTree` and `SharedMergeTree`. Take care when you apply chordin's suggestion to other engines such as `ReplacingMergeTree`, where the key also decides which rows are the same row.
- The queries run on one thread. On a server with many threads, a query with `LIMIT` that stops early may read more rows than chordin reports.
- On a sample, the share of a query that stops at its `LIMIT` does not predict its share of the full table. That share can be lower, by up to the sampling ratio, and chordin cannot tell from the sample by how much. A note names such a query. When it stops under today's ordering, the note also shows what the other queries read on average without it.
- A time without a zone, like `'2026-01-02 03:00:00'`, is read as UTC. If your server runs in another zone, such a query can read other rows in the trial.
- `chordin pull` reads the query log through the cluster named `default`, which ClickHouse Cloud and the stock server configuration have. Other cluster names are not supported.

## Misc

chordin is named after [a protein](https://www.uniprot.org/uniprotkb/Q9H2X0/entry) that helps lay out the body of an early vertebrate embryo. An `ORDER BY` lays out a table just as early. The name also holds `ch` for ClickHouse and `ord` for `ORDER BY`.

chordin has no SQL parser. It asks `clickhouse local` whenever something needs an understanding of SQL, so the syntax your ClickHouse version accepts is the syntax that works.

The bars in the report are drawn in eighths of a character, which is why 27% and 28% look different.
