# Phase 2, step 2: schema and fast reset

Part of the phase 2 plan: [`../phase2-plan.md`](../phase2-plan.md). Decisions: D-069, D-070.

**What it does.** It adds vulnshop's tables (`schema.sql`), its starting rows (`seed.sql`), and `reset.py`. `reset.py` has two kinds of reset:

| Reset | What it does | When | Time |
|---|---|---|---|
| `fresh(db)` | `DROP DATABASE db WITH (FORCE)`, then `CREATE DATABASE db TEMPLATE db_template` | before the app starts | about 150 ms |
| `reset_data(conn)` | `TRUNCATE` every table, `RESTART IDENTITY`, load `seed.sql` again, in one transaction | between runs, while the app runs | about 10 ms |

**Why it matters.** Every run of a race test must start from the same data, or we cannot compare runs. Phase 6's oracle needs the same thing.

## New words

| Word | Meaning |
|---|---|
| Template database | A database that Postgres copies file by file to make a new one. `CREATE DATABASE x TEMPLATE t`. |
| `WITH (FORCE)` | Makes `DROP DATABASE` close every open connection to it first (Postgres 13 and later). Without it, the drop fails while the app is connected. |
| `TRUNCATE ... RESTART IDENTITY` | Empties tables at once and sets `serial` counters back to 1. |
| Seed | The starting rows. |

## What I found (and why there are two resets)

The plan was one reset: the template copy (D-012). I tried it while the app was running:

1. **No pool check.** `DROP ... WITH (FORCE)` closed the app's 4 pooled connections. The next 3 `/health` calls answered **500**. The pool did not know its connections were dead.
2. **With the pool's check (`check=ConnectionPool.check_connection`).** No 500s, but the first request after the reset took **7.1 seconds**. The pool found each dead connection, waited 1 s, then 2 s, then 4 s (its backoff) before it gave a good one.

Both are too bad for 200 runs in a row. So between runs we reset the data in place (`reset_data`, 10 ms, 20 tries). The app's connections stay open, and the app needs no check. The template copy stays for a fresh start before the app runs.

**This matters for phase 6.** The oracle resets the database under a real app that we do not control. Real pools behave like this one. Options for then: reset data in place as here, restart the app, or let the proxy itself reconnect upstream after a reset. That is a phase 6 decision; D-070 records the evidence.

## Result

- `python reset.py --template` builds the template and a fresh `vulnshop`. Five `fresh` runs: 30 to 73 ms with no app connected.
- `reset_data` while the app ran: 8 to 15 ms (20 runs). After it, `/redeem?code=SAVE10` answered 200 again, then 409, with no errors in the app log.
- Resets connect to Postgres directly, not through the proxy, so they are not in the trace.
