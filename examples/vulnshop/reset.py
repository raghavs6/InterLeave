"""Reset vulnshop's database. Test database only, never production.

Two kinds of reset (D-069, D-070):

    python reset.py --template   # build <db>_template from schema.sql + seed.sql, then a fresh <db>
    python reset.py              # a fresh <db>: drop it, copy it from <db>_template (D-012)

`fresh` closes every open connection to <db>, so do it before the app starts.
Between runs while the app is running, use reset_data() (race.py does): it empties
the tables and loads seed.sql again, and the app's connections stay open.

ADMIN_DATABASE_URL names the server and a maintenance database (default: libpq's
env vars with dbname=postgres). Resets connect to Postgres directly, not through
the proxy, so they never show up in the trace.
"""

import argparse
import os
import pathlib
import time

import psycopg
from psycopg import sql

HERE = pathlib.Path(__file__).parent
SCHEMA = (HERE / "schema.sql").read_text()
SEED = (HERE / "seed.sql").read_text()
TABLES = ["coupons", "redemptions", "redemptions_safe", "products", "orders", "accounts", "doctors"]


def admin_url():
    return os.environ.get("ADMIN_DATABASE_URL", "dbname=postgres")


def connect(db):
    """A direct connection to database `db` on the admin server."""
    return psycopg.connect(admin_url(), dbname=db, autocommit=True)


def build_template(db="vulnshop"):
    """Create <db>_template from schema.sql and seed.sql. Replaces an old one."""
    template = f"{db}_template"
    with psycopg.connect(admin_url(), autocommit=True) as admin:
        admin.execute(sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(template)))
        admin.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(template)))
    with connect(template) as conn:
        conn.execute(SCHEMA)
        conn.execute(SEED)


def fresh(db="vulnshop"):
    """Drop <db> and copy it from <db>_template. WITH (FORCE) closes open connections."""
    with psycopg.connect(admin_url(), autocommit=True) as admin:
        admin.execute(sql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(sql.Identifier(db)))
        admin.execute(
            sql.SQL("CREATE DATABASE {} TEMPLATE {}").format(sql.Identifier(db), sql.Identifier(f"{db}_template"))
        )


def reset_data(conn):
    """Empty every table and load seed.sql again, in one transaction, on `conn`
    (a direct connection from connect()). The app's idle connections stay open."""
    with conn.transaction():
        conn.execute(
            sql.SQL("TRUNCATE {} RESTART IDENTITY").format(sql.SQL(", ").join(map(sql.Identifier, TABLES)))
        )
        conn.execute(SEED)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--db", default="vulnshop", help="database name (default: vulnshop)")
    parser.add_argument("--template", action="store_true", help="build the template from schema.sql and seed.sql first")
    args = parser.parse_args()
    if args.template:
        build_template(args.db)
    start = time.monotonic()
    fresh(args.db)
    print(f"fresh {args.db} in {(time.monotonic() - start) * 1000:.0f} ms")
