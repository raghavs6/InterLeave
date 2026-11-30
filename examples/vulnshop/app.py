"""vulnshop: a tiny shop app with race bugs planted on purpose.

It is the test target for InterLeave. Use a test database only, never production.

Run it (DATABASE_URL points at the InterLeave proxy, not at Postgres):

    DATABASE_URL=postgresql://postgres@127.0.0.1:6432/postgres \
        uvicorn app:app --port 8000
"""

import os
from contextlib import asynccontextmanager

from fastapi import FastAPI
from psycopg_pool import ConnectionPool

# The pool holds 4 connections, so two requests can run at the same time.
# With 1 connection, the second request waits at the pool and no race can happen (D-066).
POOL_SIZE = 4

pool = ConnectionPool(os.environ["DATABASE_URL"], min_size=POOL_SIZE, max_size=POOL_SIZE, open=False)


@asynccontextmanager
async def lifespan(_app):
    # Open all connections before the first request; fail at startup if the database is down.
    pool.open(wait=True, timeout=10)
    yield
    pool.close()


app = FastAPI(lifespan=lifespan)


# A plain `def` (not `async def`): FastAPI runs it in a thread pool,
# so two requests run at the same time, each on its own connection (D-066).
@app.get("/health")
def health():
    with pool.connection() as conn:
        (one,) = conn.execute("SELECT 1").fetchone()
    return {"ok": one == 1}
