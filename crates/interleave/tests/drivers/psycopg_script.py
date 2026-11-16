"""Runs a fixed set of queries with psycopg 3 through the interLeave proxy.

Started by the Rust test `psycopg_runs_are_traced`, which then checks the trace.
Usage: python psycopg_script.py <proxy port>
"""

import sys

import psycopg

port = int(sys.argv[1])
# Default mode (not autocommit): psycopg sends BEGIN before the first query and
# COMMIT when the block ends, like most apps do.
with psycopg.connect(host="127.0.0.1", port=port, sslmode="disable") as conn:
    conn.execute("SELECT 1")  # no values: a simple Query
    conn.execute("SELECT %s::int + 1", (41,))  # a value: extended protocol, unnamed
    for i in range(6):  # psycopg prepares a named statement on the 6th run
        conn.execute("SELECT %s::text", (f"v{i}",))
    with conn.pipeline():  # 3 statements sent before any answer
        for i in range(3):
            conn.execute("SELECT %s::int * 2", (i,))
    with conn.cursor() as cur:
        cur.executemany("SELECT %s::int", [(1,), (2,), (3,)])
