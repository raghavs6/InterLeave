"""vulnshop: a tiny shop app with race bugs planted on purpose.

It is the test target for InterLeave. Use a test database only, never production.

Run it (DATABASE_URL points at the InterLeave proxy, not at Postgres):

    DATABASE_URL=postgresql://postgres@127.0.0.1:6432/vulnshop \
        uvicorn app:app --port 8000

Each racy endpoint reads, decides in Python, then writes. Two requests at the same
time can both read the old value. Each safe twin fixes that in a different way
(D-064). Every endpoint takes its inputs as query parameters and answers 200 on
success or 409 when the request is refused (coupon used, out of stock, and so on).
"""

import os
from contextlib import asynccontextmanager

from fastapi import FastAPI, HTTPException
from psycopg import errors
from psycopg_pool import ConnectionPool

# The pool holds 4 connections, so two requests can run at the same time.
# With 1 connection, the second request waits at the pool and no race can happen (D-066).
POOL_SIZE = 4

# No connection check: between runs, race.py resets the data in place, so these
# connections never die while the app runs (D-070).
pool = ConnectionPool(os.environ["DATABASE_URL"], min_size=POOL_SIZE, max_size=POOL_SIZE, open=False)


@asynccontextmanager
async def lifespan(_app):
    # Open all connections before the first request; fail at startup if the database is down.
    pool.open(wait=True, timeout=10)
    yield
    pool.close()


app = FastAPI(lifespan=lifespan)

# Every endpoint is a plain `def` (not `async def`): FastAPI runs it in a thread pool,
# so two requests run at the same time, each on its own connection (D-066).
#
# `with pool.connection() as conn:` borrows a connection. psycopg sends BEGIN before the
# first statement. When the block ends it sends COMMIT, or ROLLBACK if an exception
# (also HTTPException) leaves the block.


def refuse(reason):
    """Answer 409. Raised inside the `with` block, so the transaction rolls back."""
    raise HTTPException(status_code=409, detail=reason)


@app.get("/health")
def health():
    with pool.connection() as conn:
        (one,) = conn.execute("SELECT 1").fetchone()
    return {"ok": one == 1}


# --- Coupon pair: check-then-insert --------------------------------------------------


@app.post("/coupons")
def create_coupon(code: str):
    """Make a new unused coupon. A request recorded before /redeem can create the
    coupon it redeems, so the attack must replay it first (D-142)."""
    try:
        with pool.connection() as conn:
            conn.execute("INSERT INTO coupons (code) VALUES (%s)", (code,))
    except errors.UniqueViolation:
        refuse("coupon already exists")
    return {"ok": True}


@app.post("/redeem")
def redeem(code: str):
    """RACY: read "is it used?", then insert. Two requests can both read "not used"."""
    with pool.connection() as conn:
        row = conn.execute("SELECT used FROM coupons WHERE code = %s", (code,)).fetchone()
        if row is None or row[0]:
            refuse("coupon unknown or already used")
        conn.execute("INSERT INTO redemptions (code) VALUES (%s)", (code,))
        conn.execute("UPDATE coupons SET used = true WHERE code = %s", (code,))
    return {"ok": True}


@app.post("/redeem_safe")
def redeem_safe(code: str):
    """SAFE: same steps, but redemptions_safe has UNIQUE (code). The second insert waits
    for the first transaction, then fails with a unique violation."""
    try:
        with pool.connection() as conn:
            row = conn.execute("SELECT used FROM coupons WHERE code = %s", (code,)).fetchone()
            if row is None or row[0]:
                refuse("coupon unknown or already used")
            conn.execute("INSERT INTO redemptions_safe (code) VALUES (%s)", (code,))
            conn.execute("UPDATE coupons SET used = true WHERE code = %s", (code,))
    except errors.UniqueViolation:
        refuse("coupon already used")
    return {"ok": True}


# --- Stock pair: oversell -------------------------------------------------------------


@app.post("/buy")
def buy(product: int):
    """RACY: read the stock, then write stock - 1 computed in Python."""
    with pool.connection() as conn:
        row = conn.execute("SELECT stock FROM products WHERE id = %s", (product,)).fetchone()
        if row is None or row[0] < 1:
            refuse("out of stock")
        conn.execute("UPDATE products SET stock = %s WHERE id = %s", (row[0] - 1, product))
        conn.execute("INSERT INTO orders (product_id) VALUES (%s)", (product,))
    return {"ok": True}


@app.post("/buy_safe")
def buy_safe(product: int):
    """SAFE: FOR UPDATE locks the row at the read. The second request waits, then reads 0."""
    with pool.connection() as conn:
        row = conn.execute("SELECT stock FROM products WHERE id = %s FOR UPDATE", (product,)).fetchone()
        if row is None or row[0] < 1:
            refuse("out of stock")
        conn.execute("UPDATE products SET stock = %s WHERE id = %s", (row[0] - 1, product))
        conn.execute("INSERT INTO orders (product_id) VALUES (%s)", (product,))
    return {"ok": True}


# --- Transfer pair: lost update ---------------------------------------------------------


@app.post("/transfer")
def transfer(src: int, dst: int, amount: int):
    """RACY: read the balance, then write balance - amount computed in Python.
    Two transfers can both read 100; both write 40, and the money is paid out twice."""
    with pool.connection() as conn:
        row = conn.execute("SELECT balance FROM accounts WHERE id = %s", (src,)).fetchone()
        if row is None or row[0] < amount:
            refuse("not enough money")
        conn.execute("UPDATE accounts SET balance = %s WHERE id = %s", (row[0] - amount, src))
        conn.execute("UPDATE accounts SET balance = balance + %s WHERE id = %s", (amount, dst))
    return {"ok": True}


@app.post("/transfer_safe")
def transfer_safe(src: int, dst: int, amount: int):
    """SAFE: no read first. One UPDATE checks and writes. Postgres re-checks the WHERE
    after it waits for the other transaction's row lock."""
    with pool.connection() as conn:
        cur = conn.execute(
            "UPDATE accounts SET balance = balance - %s WHERE id = %s AND balance >= %s",
            (amount, src, amount),
        )
        if cur.rowcount != 1:
            refuse("not enough money")
        conn.execute("UPDATE accounts SET balance = balance + %s WHERE id = %s", (amount, dst))
    return {"ok": True}


# --- On-call pair: write skew ---------------------------------------------------------


@app.post("/oncall/leave")
def oncall_leave(doctor: int):
    """RACY: "is someone else on call?", then take myself off. Two doctors can both see 2
    on call, and both leave. Each writes a different row, so no lock stops them."""
    with pool.connection() as conn:
        row = conn.execute("SELECT shift FROM doctors WHERE id = %s", (doctor,)).fetchone()
        if row is None:
            refuse("unknown doctor")
        (on_call,) = conn.execute(
            "SELECT count(*) FROM doctors WHERE shift = %s AND on_call", (row[0],)
        ).fetchone()
        if on_call < 2:
            refuse("you are the last one on call")
        conn.execute("UPDATE doctors SET on_call = false WHERE id = %s", (doctor,))
    return {"ok": True}


@app.post("/oncall/leave_safe")
def oncall_leave_safe(doctor: int):
    """SAFE: the same steps under SERIALIZABLE. Postgres sees that the two transactions
    read what the other wrote, and fails one with a serialization error (SQLSTATE 40001)."""
    try:
        with pool.connection() as conn:
            conn.execute("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
            row = conn.execute("SELECT shift FROM doctors WHERE id = %s", (doctor,)).fetchone()
            if row is None:
                refuse("unknown doctor")
            (on_call,) = conn.execute(
                "SELECT count(*) FROM doctors WHERE shift = %s AND on_call", (row[0],)
            ).fetchone()
            if on_call < 2:
                refuse("you are the last one on call")
            conn.execute("UPDATE doctors SET on_call = false WHERE id = %s", (doctor,))
    except errors.SerializationFailure:
        refuse("another doctor changed the rota at the same time; try again")
    return {"ok": True}
