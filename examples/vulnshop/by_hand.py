"""Prove each planted bug by hand: two sessions, A and B, run the app's SQL one
statement at a time, in the bad order. This is what the gate will automate (D-071).

    python by_hand.py coupon|stock|transfer|oncall

A and B connect through the proxy (PROXY_URL, default port 6432, database vulnshop).
A third connection goes straight to Postgres: it resets the data and, when a
statement does not finish within 0.5 s, asks pg_blocking_pids who blocks it.
Test database only, never production.
"""

import os
import sys
import threading

import psycopg

import reset

PROXY_URL = os.environ.get("PROXY_URL", "host=127.0.0.1 port=6432 dbname=vulnshop")


def run(title, steps, checks):
    """Run `steps`, a list of (session, sql), in order. Then print each check query."""
    print(f"=== {title}")
    watch = reset.connect("vulnshop")
    reset.reset_data(watch)
    conns = {s: psycopg.connect(PROXY_URL, autocommit=True) for s in "AB"}
    pids = {s: conns[s].info.backend_pid for s in "AB"}
    blocked = {}  # session -> thread whose statement still waits
    for session, query in steps:
        if session in blocked:  # a session runs nothing new until its last statement ends
            blocked.pop(session).join(10)

        def go(session=session, query=query):
            try:
                cur = conns[session].execute(query)
                out = cur.fetchall() if cur.description else f"{cur.statusmessage}"
            except psycopg.Error as e:
                out = f"ERROR {e.sqlstate}: {str(e).splitlines()[0]}"
            print(f"  {session}: {query}\n       -> {out}")

        thread = threading.Thread(target=go)
        thread.start()
        thread.join(0.5)
        if thread.is_alive():
            (by,) = watch.execute("SELECT pg_blocking_pids(%s)", (pids[session],)).fetchone()
            names = [s for s, pid in pids.items() if pid in by]
            print(f"  {session}: {query}\n       -> WAITING; pg_blocking_pids says {session} waits for {names}")
            blocked[session] = thread
    for thread in blocked.values():
        thread.join(10)
    for query in checks:
        print(f"  check: {query} -> {watch.execute(query).fetchall()}")
    for conn in [*conns.values(), watch]:
        conn.close()


def coupon():
    for title, table, code in [("racy /redeem", "redemptions", "SAVE10"), ("safe /redeem_safe", "redemptions_safe", "SAFE10")]:
        read = f"SELECT used FROM coupons WHERE code = '{code}'"
        insert = f"INSERT INTO {table} (code) VALUES ('{code}')"
        mark = f"UPDATE coupons SET used = true WHERE code = '{code}'"
        run(
            title,
            [("A", "BEGIN"), ("B", "BEGIN"), ("A", read), ("B", read),
             ("A", insert), ("A", mark), ("B", insert), ("A", "COMMIT"), ("B", mark), ("B", "COMMIT")],
            [f"SELECT count(*) AS redemptions FROM {table} WHERE code = '{code}'"],
        )


def stock():
    for title, product, lock in [("racy /buy", 1, ""), ("safe /buy_safe", 2, " FOR UPDATE")]:
        read = f"SELECT stock FROM products WHERE id = {product}{lock}"
        write = [f"UPDATE products SET stock = 0 WHERE id = {product}", f"INSERT INTO orders (product_id) VALUES ({product})"]
        # Racy: B read 1, so B also writes 0 and inserts an order. Safe: B reads 0 after
        # A commits, so the app refuses (409) and rolls back.
        b_after = [("B", w) for w in write] + [("B", "COMMIT")] if not lock else [("B", "ROLLBACK")]
        run(
            title,
            [("A", "BEGIN"), ("B", "BEGIN"), ("A", read), ("B", read)] + [("A", w) for w in write] + [("A", "COMMIT")] + b_after,
            [f"SELECT stock, (SELECT count(*) FROM orders WHERE product_id = {product}) AS orders FROM products WHERE id = {product}"],
        )


def transfer():
    run(
        "racy /transfer",
        [("A", "BEGIN"), ("B", "BEGIN"),
         ("A", "SELECT balance FROM accounts WHERE id = 1"), ("B", "SELECT balance FROM accounts WHERE id = 1"),
         ("A", "UPDATE accounts SET balance = 40 WHERE id = 1"), ("A", "UPDATE accounts SET balance = balance + 60 WHERE id = 2"),
         ("B", "UPDATE accounts SET balance = 40 WHERE id = 1"), ("A", "COMMIT"),
         ("B", "UPDATE accounts SET balance = balance + 60 WHERE id = 2"), ("B", "COMMIT")],
        ["SELECT sum(balance) AS total FROM accounts WHERE id IN (1, 2)"],
    )
    debit = "UPDATE accounts SET balance = balance - 60 WHERE id = 3 AND balance >= 60"
    run(
        "safe /transfer_safe",
        [("A", "BEGIN"), ("B", "BEGIN"), ("A", debit), ("B", debit),
         ("A", "UPDATE accounts SET balance = balance + 60 WHERE id = 4"), ("A", "COMMIT"), ("B", "ROLLBACK")],
        ["SELECT sum(balance) AS total FROM accounts WHERE id IN (3, 4)"],
    )


def oncall():
    for title, shift, a, b, serializable in [("racy /oncall/leave", "racy", 1, 2, False), ("safe /oncall/leave_safe", "safe", 3, 4, True)]:
        count = f"SELECT count(*) FROM doctors WHERE shift = '{shift}' AND on_call"
        level = [("A", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"), ("B", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")]
        run(
            title,
            [("A", "BEGIN"), ("B", "BEGIN")] + (level if serializable else [])
            + [("A", count), ("B", count),
               ("A", f"UPDATE doctors SET on_call = false WHERE id = {a}"),
               ("B", f"UPDATE doctors SET on_call = false WHERE id = {b}"),
               ("A", "COMMIT"), ("B", "COMMIT")],
            [count],
        )


if __name__ == "__main__":
    pairs = {"coupon": coupon, "stock": stock, "transfer": transfer, "oncall": oncall}
    if len(sys.argv) != 2 or sys.argv[1] not in pairs:
        sys.exit(f"usage: python by_hand.py {'|'.join(pairs)}")
    pairs[sys.argv[1]]()
