# How chordin works

chordin builds your table once for each candidate `ORDER BY` (an *ordering*), runs your
queries against each copy and compares how many rows they read. One build-and-measure
round is a *trial*.

## Which orderings it tries

For a plain `MergeTree` table, chordin goes through three steps.

1. It measures the current `ORDER BY`, and the table with no key (`ORDER BY tuple()`).
   The keyless table shows what every query reads when nothing is pruned.
2. It tries every column the queries mention as a single-column key. Columns that cannot
   be a key, such as `Array` columns, or `Nullable` columns in a table without
   `allow_nullable_key`, are skipped. For an `ALIAS` column a query mentions, the columns
   it is computed from are tried. Expressions in the current key, such as
   `toStartOfMonth(date)`, are tried as well.
3. It keeps the columns that made at least one query read 10% less than the keyless table
   does, and tries every ordering of two to `--depth` (default 3) of them.

`--columns "town, toYYYYMM(date)"` replaces the column choice of steps 2 and 3 with your
own list, which can contain expressions.

Six columns give 150 orderings in step 3, twenty give 7,220. When step 3 has more
orderings than `--max-trials` (default 400), chordin does not try them all. It splits the
budget evenly over the lengths, a length passing on what it does not use, and for each
length it takes the best orderings that are one column shorter and extends each of them by
every other column. A key prunes by its leading columns first, so a good three-column key
nearly always starts with a good two-column key. A note in the report says how many
orderings of each length were extended.

For every engine other than plain `MergeTree`, the `ORDER BY` also decides which rows are
the same row: `ReplacingMergeTree` drops duplicates by it and `SummingMergeTree` adds rows
up by it. A different set of key columns would change the data, so chordin only tries the
other orders of the existing key columns.

## What a trial does

chordin creates the table as you defined it, with the candidate `ORDER BY`. It keeps the
columns with their types, defaults and codecs, the engine and its arguments,
`PARTITION BY`, and the projections of the table. `Shared*MergeTree` and
`Replicated*MergeTree` become their plain counterparts.

The projections are there because the real table answers some queries from them. A lookup
that a projection of the table serves reads little under every ordering. Without the
projection, the trials would count it as a scan of the whole table, and the ranking would
lean toward a key the table does not need. When ClickHouse reads a query from a
projection of the table, the rows it read there are the rows chordin counts, and the
query's row in the report ends with `from projection` and the name. Building the
projections takes time in every trial: one that is `SELECT * ... ORDER BY ...` about
doubles it.

The skip indexes of the table are left out, and a note says so when the table has some.
What a skip index rules out depends on where the values lie among the sorted rows, and a
sample changes that. In a test with 7 million rows, a lookup through a bloom filter read
13% of the full table and 2.1% of a sample of one row in seven: a block of the sample holds
fewer rows, so fewer blocks hold a given value. A query that a skip index serves reads more
in the trials than on the real table, under every ordering.

A projection that keeps `_part_offset` is left out for the same reason. ClickHouse uses it
the way it uses a skip index, to pick the granules of the table to read: the same lookup
through such a projection read 13% of the full table and 3.3% of a sample of one row in
five.

It then inserts the sample on one thread, in the row order of the file, and sorts as much
of it in one block as fits in about a tenth of the machine's memory. A sample that fits is
written as one sorted part per partition, which is the state `OPTIMIZE TABLE ... FINAL`
would produce. chordin runs that statement only when a partition ended up with several
parts, or when the engine has to merge rows by key.

Each ordering gets a `clickhouse local` data directory of its own, inside a directory
chordin creates for the run and deletes at the end.

## What it measures

chordin runs every query unchanged and reads `read_rows` for it from `system.query_log`:
the number of rows ClickHouse read to answer the query. It also records `read_bytes`, the
number of granules the primary index selected, and the elapsed time.

The ranking uses rows read and not elapsed time, because rows read depend only on the data
and the key. The elapsed time of a query on a laptop depends on what else the laptop is
doing. Three settings make the rows read the same on every run:

- The insert runs on one thread. A parallel insert splits the rows into parts differently
  each time, and the granule boundaries move with the parts.
- The queries run with `max_threads = 1`. On several threads, a query with `LIMIT` stops
  reading at a different row on every run.
- The queries run with `use_query_condition_cache = 0`. With the cache on, a query reads
  less when an earlier query had the same filter.

Rows read are not run time. A row counts the same whether the query reads one of its
columns or all of them, and a full scan takes more or less time as the order of the rows
changes. [datasets.md](datasets.md#run-time) has runs in which the queries read fewer rows
and took about as long in total as before.

One case is worth a line in the report. A sort or a window function that follows the key
the table has today gets its rows in the order it needs. Under another key it reads the
same rows and has to sort them. When a query reads no more rows under the best ordering
and took at least twice as long in its trial, and at least 100 ms longer, the report names
it under the statements that rebuild the table. The times are those of one machine, so
this says which queries to time first and does not move the ranking.

A query that fails under the current ordering leaves the workload, with a note. This is
what happens to a query that joins a table you did not provide. A query that fails under
another ordering counts as reading the whole table there. A query with
`force_primary_key = 1` is an example.

## How it ranks

An ordering's score is the rows the queries read under it, divided by the rows in the
table and averaged over the queries. The report prints it as a percentage. `-- weight: N`
before a query makes it count N times in that average.

Orderings whose percentage prints the same are a tie. The ordering the table has today
wins a tie, because a table is not worth building again for the same percentage. Among the
others the shorter key wins, then the smaller table on disk. An ordering that reads no less
than a shorter ordering it extends, such as `(date, town, county)` next to `(date, town)`,
gets no rank, and the report leaves it out. The record still has it.

Some queries read about the same number of rows under every ordering: a query without a
filter, or one that ClickHouse answers from the row counts and sums it keeps for each part.
The report lists them and gives the percentage over the remaining queries, so that a table
with many full scans still shows what the key changes.

ClickHouse counts a row each time a query reads it. A query with several subqueries over
the table, or a self-join, reads the table more than once. A query with `ORDER BY ... LIMIT`
reads the few rows it keeps a second time, to fetch the columns it did not sort by. The
percentage of such a query can exceed 100%, and a note names the queries where it does.

## Projection candidates

The best ordering can leave one query expensive. chordin names a query a projection
candidate when both of these hold:

- Under the best ordering, the query reads half the table or more.
- Under some other ordering, it reads at most a quarter of that, and the index of that
  ordering selects at most a quarter of the granules.

The second half of that condition leaves out a query such as
`... ORDER BY views DESC LIMIT 10`. In a table sorted by `views` it reads in key order and
stops after ten rows, but ClickHouse picks a projection by the granules its index selects,
and a projection sorted by `views` selects all of them.

For each candidate, chordin takes the shortest ordering that serves the query. It then
builds the table once more under the best ordering, with one projection per candidate
defined before the insert, and runs the queries against it.

A query that ClickHouse does not read from its projection stops being a candidate, and a
note says so. This happens, for example, to a query that filters by the projection's column
and sorts by the first column of the table's key: ClickHouse 26.11 reads it from the table
in key order and does not consider the projection.

The report prints the `ALTER TABLE ... ADD PROJECTION` statements for the candidates that
remain, with the percentage of rows read and the size on disk measured on that table.

Each projection is `SELECT * ... ORDER BY ...`, a second copy of every column, so it adds
about as much as the table itself takes. When the query reads few columns of a wide table,
a projection with only those columns costs less. chordin does not know which columns a
query reads, and does not propose one.

## Samples and granules

ClickHouse reads a table in granules of 8,192 rows unless the table says otherwise, and a
key can only skip whole granules. In a sample of one row in seven, a granule of 8,192 rows
covers seven times as much of the data as it does in the full table. Selective queries then
look less selective than they are, and keys with several columns look worse than they are.

`--table-rows N` tells chordin how many rows the real table has. chordin divides
`index_granularity` and `index_granularity_bytes` by the sampling ratio, so that a granule
covers the same share of the data as in the real table. [datasets.md](datasets.md) compares
percentages measured this way with those of the full tables.

Smaller granules do not correct a query that stops at its `LIMIT`. Such a query can read
until it has its rows, which is about as many rows in the sample as in the table, and that
is a larger share of the sample. On a table of 2,000,000 rows, `WHERE user_id = 77 LIMIT 5`
read 2.5% of the table and 37% of a sample of one row in ten. A query that filters and has
no `LIMIT` read the same share of both. Not every query that stops at its `LIMIT` reads a
number of rows this way. In the UK price paid table of [datasets.md](datasets.md), sorted by
`(county, town, date)`, `WHERE postcode1 = 'SW1A' ORDER BY date DESC LIMIT 20` read 63% of
a sample of one row in seven and 56% of the full table. So on a sample, the share of a
query that stops at its `LIMIT` does not predict its share of the table.

chordin leaves these figures as measured and says in a note which way they can be off. When
the data file is a sample, chordin asks `EXPLAIN ESTIMATE` how many rows the index selects
for each query that has a `LIMIT` of its own, outside any subquery, and no `JOIN`. A query
that read clearly fewer stopped before the end, and the note names it:

- A query that stops under today's ordering may read less of the table today than the
  report shows, by up to the sampling ratio. The best ordering then looks better for this
  query than it is. The note also gives what the other queries read on average, today and
  under the best ordering, so that you can see how much of the gain rests on this query.
- A query that stops under the best ordering may read less of the table under that
  ordering than the report shows. The best ordering then looks worse for this query than
  it is.

A query that stops under both orderings is named in both notes: the report cannot say how
the two orderings compare for it. The ranking does not change. It uses the figures as
measured, with these queries included.

A projection with `GROUP BY` does not shrink with the sample this way. It keeps one row per
group, and a sample has more groups per row than the full table. A query that is read from
such a projection reads a larger share of the sample: in a test with 7 million rows and
2 million groups, 79% of a sample of one row in seven against 28% of the full table.

## Sizes on disk

The report shows the size of each trial table, because the sort order changes how well the
rows compress. These are the sizes of the sample, written the way your ClickHouse version
writes a part of that size.

How much the size changes between two orderings does not carry over from a sample to the
full table. Sorting puts equal values next to each other, and the full table has longer runs
of them than a sample does. In the runs in [datasets.md](datasets.md), the best ordering made
the OnTime sample 1% larger and the full table 12.5% larger. For UK price paid it was 36%
and 57%. The percentage of rows read does carry over, and the same runs show how closely.
