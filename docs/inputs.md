# Preparing the inputs

chordin needs three files: the table definition, a sample of the rows and the queries.
[`chordin pull`](pull.md) writes all three from a running server. This page is about
preparing them by hand.

## The table definition

Save the output of `SHOW CREATE TABLE` to a file:

```
clickhouse client --query "SHOW CREATE TABLE db.events FORMAT TSVRaw" > schema.sql
```

chordin runs the `CREATE TABLE` statement it finds in the file and no other statement, so
a longer setup script also works. When the file has several `CREATE TABLE` statements,
pick one with `--table db.events`.

A statement taken from a server can name what only that server has: a cluster in
`ON CLUSTER`, a storage policy, a disk, or a volume in the `TTL`. When `clickhouse local`
refuses the statement for one of these, chordin leaves that part out and says so in a note.
None of them changes what a query reads. A statement saved without `FORMAT TSVRaw`, on one
line with `\n` in it, is read as well.

## The sample

A sample has to keep the value ranges of the table. Two common shortcuts do not:

- The first N rows are one corner of the current sort order. The leading key columns
  hardly vary in them.
- The most recent month has one month of dates. Every filter on a date looks useless.

A filter on a hash of some column keeps every range represented. This takes one row in
twenty:

```
clickhouse client --query "
    SELECT * FROM db.events WHERE cityHash64(event_id) % 20 = 0
    INTO OUTFILE 'sample.parquet' FORMAT Parquet"
clickhouse client --query "SELECT count() FROM db.events"
```

Pass the row count as `--table-rows`. chordin builds one copy of the table per candidate
`ORDER BY`, a *trial table*, from the sample. Without `--table-rows`, granules in the
trial tables are as large as in the real table while holding twenty times as much of the
data, and selective queries read a larger share of the sample than they read of the table.
[how-it-works.md](how-it-works.md#samples-and-granules) has the reasoning.

chordin reads any format `clickhouse local` recognizes by the file name, such as
`.parquet`, `.csv` with a header row, or `.native`. It matches columns by name, and it
fills `MATERIALIZED` columns from their expressions.

A few million rows are enough for most tables. Each trial table gets the whole sample, so
the size of the sample sets the run time. On a laptop with 15 cores, building and
measuring one trial table took about 2 seconds for 4.5 million rows of 14 columns and
about 12 seconds for 5 million rows of 105 columns.

## The queries

Put the `SELECT` statements in one file, separated by semicolons, written against the real
table name. chordin runs them as they are.

```sql
SELECT count() FROM db.events WHERE tenant = 42;

-- weight: 20
SELECT kind, avg(value) FROM db.events
WHERE tenant = 7 AND day >= '2024-06-01' GROUP BY kind;
```

`-- weight: 20` makes the second query count twenty times in the ranking. Use it when one
query runs far more often than another. The counts in `system.query_log` are a good source
for the weights. A weight is a number above 0 and up to 1,000,000,000. A line chordin does
not read as one gets a note, and the query counts once.

Statements that are not `SELECT` are left out with a note. So is a query that fails on the
local table, for example because it reads a dictionary that is not there, and a query with
`INTO OUTFILE`, which cannot write its file once per ordering.

### The time zone

A time without a zone means the time in the zone of the server that runs the query:

```sql
SELECT count() FROM db.events WHERE at >= '2023-02-28 23:00:00';
```

On a server in UTC this is the last hour of February. Read in Tokyo's zone, the same text
is a moment nine hours earlier, and the query reads ten hours. On a sample of a table of
sensor readings that ends soon after that hour, it read 122 rows as UTC and 1,310 as Tokyo
time.

chordin runs the trial in UTC on every machine, because ClickHouse Cloud runs in UTC. For
a server in another zone, such a query can read other rows in the trial than on the
server. `chordin pull` says so when it meets one.

## The search space

chordin picks the candidate columns from the queries. `--columns` sets them by hand, which
is the way to try expressions:

```
chordin try ... --columns "tenant, toStartOfHour(ts), kind"
```

`--depth` is the longest key to try (default 3). `--max-trials` caps the number of
multi-column candidates (default 400).

## Disk and memory

The trial tables live in a directory chordin creates under the system temp directory and
removes at the end. `--work-dir DIR` puts that directory under `DIR` instead. `--keep`
leaves it in place, with every trial table and the scripts that built it. A run you
interrupt also leaves its directory behind. Its name starts with `chordin-`.

chordin sorts the sample in memory in one piece when it fits in about a tenth of the
machine's memory. A larger sample is sorted in pieces of that size, which are then merged.
