# chordin

Brute-force the `ORDER BY` of a ClickHouse table.

chordin takes a table definition, a sample of the table's rows and the queries you run
against it. It builds the table once per candidate `ORDER BY` in `clickhouse local`, runs
every query against every candidate, and ranks the candidates by how much of the table the
queries had to read. Nothing touches a server: all trials run on your machine.

```
chordin try --schema schema.sql --data sample.parquet --queries queries.sql \
    --table-rows 31791593 --record run.json
```

<!-- example:begin -->
On the UK price paid table (31.8 million rows, a sample of one row in seven, six queries)
the report reads:

```
chordin 0.1.0  ·  uk.uk_price_paid  ·  MergeTree
4,544,811 rows, a sample of 31,791,593  ·  6 queries  ·  161 orderings tried in 10m49s

  today  ORDER BY (postcode1, postcode2, addr1, addr2)  83%  ██████████████████████████▋
  best   ORDER BY (county, town, date)                  27%  ████████▊

  The queries read 3.1× less of the table: 27% on average instead of 83%.
  Of the 6 queries: 5 read less, 1 reads more (q6).
  On disk these rows take 58.6 MiB today and 79.7 MiB under the best ordering (+36%).

queries  share of the table's rows each one reads
                                                                        today     best
  q1  WHERE town = 'LONDON'                                              100%  →   13%  7.8× less
  q2  WHERE district = 'CAMDEN' AND date >= '2020-01-01'                 100%  →   46%  2.2× less
  q3  WHERE county = 'GREATER MANCHESTER' AND date >= '2022-01-01'       100%  →  1.1%  90× less
  q4  WHERE town = 'BRISTOL' AND type = 'flat' AND date >= '2021-01-0…   100%  →  5.1%  20× less
  q5  WHERE date BETWEEN '2023-01-01' AND '2023-03-31'                   100%  →   35%  2.9× less
  q6  WHERE postcode1 = 'SW1A'                                          0.05%  →   63%  1,224× more  projection candidate

ranking  read: share of the table's rows the queries read, averaged over the queries
    #  ORDER BY                              read                 on disk    q1     q2    q3     q4     q5     q6
    1  (county, town, date)                   27%  ███▎          79.7 MiB   13%    46%  1.1%   5.1%    35%    63%
    2  (date, postcode1)                      28%  ███▍          78.6 MiB  100%    21%   14%    18%  0.67%    17%
    3  (date, district)                       28%  ███▍          79.4 MiB  100%    20%   14%    18%  0.67%    18%
    4  (date, town)                           28%  ███▍          80.4 MiB   99%    21%   14%    17%  0.67%    18%
    5  (date, type)                           28%  ███▍          84.6 MiB  100%    21%   14%    17%  0.67%    18%
    6  (date)                                 29%  ███▍          86.9 MiB  100%    21%   14%    18%  0.70%    18%
    7  (district, town, date)                 31%  ███▊          77.7 MiB   24%  0.10%   45%    14%    41%    62%
    8  (town, date)                           32%  ███▉          81.2 MiB  7.6%    44%   37%  0.28%    32%    75%
    9  (town, district, date)                 32%  ███▉          77.2 MiB  7.6%    25%   45%  0.41%    41%    74%
   10  (town, county, date)                   32%  ███▉          79.9 MiB  7.6%    47%   25%  0.41%    36%    76%
       …
  104  (postcode1, postcode2, addr1, addr2)   83%  ██████████    58.6 MiB  100%   100%  100%   100%   100%  0.05%  ← today
       …
  107  tuple()                               100%  ████████████  93.0 MiB  100%   100%  100%   100%   100%   100%  ← no key
  not listed: 54 orderings that read no less than a shorter ordering they extend

next
  Build the table again under the best ordering, next to the one you have, and run the queries
  against it:

    CREATE TABLE uk.uk_price_paid_chordin AS uk.uk_price_paid
    ENGINE = MergeTree ORDER BY (county, town, date);
    INSERT INTO uk.uk_price_paid_chordin SELECT * FROM uk.uk_price_paid;

  q6 reads 63% of the table under (county, town, date), and 0.05% of a table sorted by
  (postcode1). A projection keeps the rows a second time in that order, inside the table:

    ALTER TABLE uk.uk_price_paid_chordin ADD PROJECTION by_postcode1 (SELECT * ORDER BY postcode1);
    ALTER TABLE uk.uk_price_paid_chordin MATERIALIZE PROJECTION by_postcode1;

  With it the queries would read about 17% of the table on average. That figure is put
  together from separate trials: chordin did not build the projection. Expect it to add about
  what a table in that order takes, 77.4 MiB for these rows.

notes
  granules hold 1171 rows instead of 8192: the data file has 4544811 of the table's 31791593
    rows, and a granule covers the same share of the data as on the real table
  not combined further, no query reads less with them as the key: price, addr1, street
```
<!-- example:end -->

## Requirements

- The `clickhouse` binary on `PATH` (chordin runs it as `clickhouse local`), or its location
  in `--clickhouse` / `CHORDIN_CLICKHOUSE`
- Rust, to build: `cargo build --release` leaves the binary in `target/release/chordin`

## Inputs

**`--schema`** is a SQL file with the table's `CREATE TABLE` statement. Other statements in
the file are ignored, so the output of `SHOW CREATE TABLE` or a whole setup script both
work. `Shared*MergeTree` and `Replicated*MergeTree` are created as their plain counterparts.

**`--data`** is a sample of the rows, in any format `clickhouse local` recognises from the
file name (Parquet, CSV with a header, Native, ...). Columns are matched by name. Take a
sample that keeps the shape of the data: the first N rows of a table are one corner of its
current sort order, and the last month of a table makes every filter on a date look useless.
A filter such as `WHERE cityHash64(id) % 100 = 0` keeps every value range represented.

**`--table-rows`** is the number of rows in the real table, when `--data` is a sample of it.
A granule holds a fixed number of rows (8192 unless the table says otherwise), so in a
sample of one row in seven a granule covers seven times as much of the data, and a key
prunes far less than it does on the real table. With `--table-rows`, the trial tables get
granules that are smaller by the sampling ratio, and the shares come out close to those of
the full table (within about a point on the example above, which was checked against the
full 31.8 million rows).

**`--queries`** is a SQL file with the `SELECT` statements to measure, separated by
semicolons, written against the real table name. A `-- weight: N` comment in front of a
statement makes it count N times in the ranking.

## What gets tried

1. The table's current `ORDER BY`, and the table with no key at all (`ORDER BY tuple()`)
2. Every column the queries mention, alone
3. Every ordering of 2 to `--depth` (default 3) of the columns that made at least one
   query read less in step 2

`--columns "town, toYYYYMM(date)"` replaces steps 2 and 3's column choice with your own
list, which may contain expressions. `--max-trials` (default 400) caps step 3; the depth is
reduced until the number of orderings fits.

For every engine other than plain `MergeTree` the sorting key also decides which rows count
as the same row (`ReplacingMergeTree`, `SummingMergeTree`, ...). There chordin only tries
the different orders of the existing key columns.

## What gets measured

Each trial creates the table with the candidate key, inserts the sample, merges it into one
part per partition and runs the queries. The number that ranks a candidate is `read_rows`
from the query log: the rows ClickHouse had to read for each query, as a share of the table,
averaged over the queries by weight. It depends on the data and the key and not on how busy
the laptop is, which is why it is used instead of the elapsed time. The size on disk is
reported next to it, since the sort order changes how well the table compresses.

The same inputs give the same numbers on every run. Two things are fixed for that:

- The sample is inserted on one thread, in the row order of the file. A parallel insert
  splits the rows into parts differently each time, and the granule boundaries of the
  merged part move with it.
- The queries run with `max_threads = 1`. On several threads a query with `LIMIT` stops
  reading at a different point on every run, and orderings that are close to each other
  swap places from one run to the next.

A query that fails under some ordering (one with `force_primary_key`, for example) counts
as reading the whole table there. A query that fails under the current ordering is left out
of the workload, with a note.

Orderings whose share prints the same count as a tie: the shorter key is ranked first, then
the one that is smaller on disk. An ordering that reads no less than a shorter ordering it
extends (`(date, town, county)` next to `(date, town)`) gets no rank and is left out of the
report.

When the best ordering leaves a query reading half the table or more, and another ordering
serves that query at least four times better, the query is a projection candidate. The
report prints the `ALTER TABLE ... ADD PROJECTION` statements for it and what the queries
would read with the projection in place. That last figure is put together from separate
trials; chordin does not build the projection.

## Output

There are two outputs, for two readers.

**The report** is for a person. It goes to stdout: the ordering the table has today next to
the best one, what each query reads under both, the ranking, and the statements to rebuild
the table. It is colored when stdout is a terminal (`--color always|never` overrides,
`NO_COLOR` is honored). `--top N` sets how many rows of the ranking are printed.

**The record** is for a program or an agent that picks the work up later. `--record FILE`
writes it next to the report; `--json` prints it on stdout instead of the report. It is
JSON with, in this order:

- `how_to_read`: what the fields mean
- `run`: versions, inputs, options, and how the trials were measured
- `summary`: the best and the current ordering, each query under both, projection
  candidates with their statements, the statements to rebuild the table
- `table`, `queries`: the inputs as chordin understood them
- `trials`: every ordering tried, best first, one line each, with the rows, bytes and
  granules every query read and how long it took
- `notes`: what was left out or adjusted

The conclusions sit in the first screenful and each trial has a line of its own, so
`head`, `grep` and `jq` all work on it:

```
jq '.summary.best, .summary.current' run.json
grep '"order_by": \["date"' run.json
```

`chordin show run.json` prints the report again from a record, without running anything.

While it runs, chordin reports on stderr: one line that is redrawn when stderr is a
terminal, one line per trial otherwise. `--quiet` turns it off.

## Limits

- The trial tables hold the sample. Without `--table-rows` a selective query reads a larger
  share of them than it would of the full table, and orderings with several key columns
  look worse than they are. Sizes on disk are those of the sample in every case.
- A query with `LIMIT` that stops early reads more rows on a multi-threaded server than the
  single-threaded count reported here.
- `PARTITION BY` is kept as it is. Skip indexes, projections, `TTL`, `SAMPLE BY` and a
  `PRIMARY KEY` shorter than the `ORDER BY` are not carried over to the trial tables.
- Queries are taken from a file. Reading them from `system.query_log` of a running service
  is planned.
