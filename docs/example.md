# A complete report

This is the report for the
[UK price paid](https://clickhouse.com/docs/get-started/sample-datasets/uk-price-paid)
table as the ClickHouse documentation defines it, with six queries that filter by town,
district, county, date and postcode. The data file holds one row in seven of the table.

```
chordin try --schema schema.sql --data sample.parquet --queries queries.sql \
    --table-rows 31791593
```

```
chordin 0.1.0  ·  uk.uk_price_paid  ·  MergeTree
4,544,811 rows, a sample of 31,791,593  ·  6 queries  ·  161 orderings tried in 5m33s

  today  ORDER BY (postcode1, postcode2, addr1, addr2)  83%  ██████████████████████████▋
  best   ORDER BY (county, town, date)                  27%  ████████▊

  The queries read 3.1× less of the table: 27% on average instead of 83%.
  Of the 6 queries: 5 read less, 1 reads more (q6).
  On disk the sample takes 36.9 MiB today and 50.2 MiB under the best ordering (+36%). The
  full table compresses better than a sample of it, by a different amount under each ordering,
  so its size can change by more or less than this.

queries  share of the table's rows each one reads
                                                                        today     best
  q1  WHERE town = 'LONDON'                                              100%  →   13%  7.8× less
  q2  WHERE district = 'CAMDEN' AND date >= '2020-01-01'                 100%  →   46%  2.2× less
  q3  WHERE county = 'GREATER MANCHESTER' AND date >= '2022-01-01'       100%  →  1.1%  90× less
  q4  WHERE town = 'BRISTOL' AND type = 'flat' AND date >= '2021-01-0…   100%  →  5.1%  20× less
  q5  WHERE date BETWEEN '2023-01-01' AND '2023-03-31'                   100%  →   35%  2.9× less
  q6  WHERE postcode1 = 'SW1A'                                          0.05%  →   63%  1,225× more  projection candidate

ranking  read: share of the table's rows the queries read, averaged over the queries
    #  ORDER BY                              read                 on disk    q1     q2    q3     q4     q5     q6
    1  (county, town, date)                   27%  ███▎          50.2 MiB   13%    46%  1.1%   5.1%    35%    63%
    2  (date, postcode1)                      28%  ███▍          78.5 MiB  100%    21%   14%    18%  0.70%    17%
    3  (date, district)                       28%  ███▍          79.3 MiB  100%    20%   14%    18%  0.70%    18%
    4  (date, town)                           28%  ███▍          80.3 MiB   99%    21%   14%    17%  0.70%    18%
    5  (date, county)                         28%  ███▍          80.8 MiB  100%    21%   14%    18%  0.70%    18%
    6  (date, type)                           28%  ███▍          84.5 MiB  100%    21%   14%    17%  0.70%    18%
    7  (date)                                 29%  ███▍          86.7 MiB  100%    21%   14%    18%  0.70%    18%
    8  (district, town, date)                 31%  ███▊          49.1 MiB   24%  0.10%   45%    14%    41%    62%
    9  (town, date)                           32%  ███▉          51.0 MiB  7.6%    44%   37%  0.28%    32%    75%
   10  (town, district, date)                 32%  ███▉          48.8 MiB  7.6%    25%   45%  0.41%    41%    74%
       …
  105  (postcode1, postcode2, addr1, addr2)   83%  ██████████    36.9 MiB  100%   100%  100%   100%   100%  0.05%  ← today
       …
  108  tuple()                               100%  ████████████  93.0 MiB  100%   100%  100%   100%   100%   100%  ← no key
  not listed: 53 orderings that read no less than a shorter ordering they extend

next
  Build the table again under the best ordering, next to the one you have, and time your
  queries on both. chordin ranks by rows read, and run time does not always follow:

    CREATE TABLE uk.uk_price_paid_chordin AS uk.uk_price_paid
    ENGINE = MergeTree ORDER BY (county, town, date);
    INSERT INTO uk.uk_price_paid_chordin SELECT * FROM uk.uk_price_paid;

  q6 reads 63% of the table under (county, town, date), and 0.05% of a table sorted by
  (postcode1). A projection keeps the rows a second time in that order, inside the table:

    ALTER TABLE uk.uk_price_paid_chordin ADD PROJECTION by_postcode1 (SELECT * ORDER BY postcode1);
    ALTER TABLE uk.uk_price_paid_chordin MATERIALIZE PROJECTION by_postcode1;

  chordin built that table to check. With the projection the queries read 17% of the table on
  average (q6 0.05%), and the sample takes 100.7 MiB on disk instead of 50.2 MiB.

notes
  granules hold 1171 rows instead of 8192: the data file has 4544811 of the table's 31791593
    rows, and a granule covers the same share of the data as on the real table
  not combined further, none of them alone makes a query read a tenth less than with no key:
    price, addr1, street
```

## Reading it

The first block is the answer: the `ORDER BY` the table has, the best one found, and what
the change costs on disk.

`queries` shows each query under the current and the best `ORDER BY`. Five read less under
`(county, town, date)`. q6 looks rows up by postcode, which the current key serves and the
best one does not, so it goes from 0.05% of the table to 63%.

`ranking` lists the ten best orderings, then the current one and the table with no key.
The columns on the right are the share each query reads under that ordering. Rows 2 to 7
start with `date` and read almost the same on average as row 1, but q1 reads 99% or 100%
of the table under them.

`next` has the statements to build the table again. Because q6 gets worse, it also
proposes a projection sorted by `postcode1`. chordin built the table with that projection
and measured it: the queries read 17% instead of 27%, and the table is twice the size.

`notes` lists what chordin adjusted or left out.
