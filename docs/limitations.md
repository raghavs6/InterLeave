# What InterLeave supports, and what it cannot do

Read this before you try InterLeave on your app. It says what was tested, what works, and where InterLeave stops. Each claim says how it was checked.

## Databases

InterLeave works with **PostgreSQL only**. It reads Postgres's wire protocol (the bytes your app's driver sends to Postgres), so it cannot work with MySQL, SQLite or other databases.

| Postgres | Status | How it was checked |
|---|---|---|
| 18 | Supported | Full test suite, in CI on every pull request. vulnshop example: 4 race bugs, 3 safe. |
| 17 | Supported | Full test suite and the vulnshop example, by hand (2026-12-29). |
| 16 | Supported | Full test suite and the vulnshop example, by hand. All real-app trials ran on 16. |
| 15 | Supported | Full test suite, in CI on every pull request. vulnshop example, by hand. |
| 14 | Supported | Full test suite and the vulnshop example, by hand (2026-12-29). |
| 13 and older | Not supported | The vulnshop example works on 13, but the recovery after a killed run fails: it uses the `pg_write_all_data` role, which came in Postgres 14. Postgres 13 is also out of support upstream. |

CI tests the oldest (15) and the newest (18) versions that the Postgres project still supports.

**Postgres-like services** (Amazon Aurora, Supabase, Neon, CockroachDB, YugabyteDB, AlloyDB) are not tested. Most of them are remote, and InterLeave refuses a remote database (see [Safety](#safety-limits)). A local Docker copy of plain Postgres is the tested path.

**Logins:** InterLeave passes the login through to Postgres unchanged, so `trust`, password (SCRAM and md5) logins work. A SCRAM login and a wrong password were checked through the proxy with `psql` on Postgres 18.

## Computers

| System | How to get InterLeave |
|---|---|
| Linux, x86_64, glibc 2.35 or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+) | Release binary |
| macOS, Apple silicon | Release binary |
| Other Linux, Intel Mac | Build from source: `cargo install --locked --git https://github.com/raghavs6/interleave interleave` (needs Rust, a C compiler and libclang) |
| Windows | Not supported. `interleave run` stops the app with the Unix `kill` program. WSL2 is not tested. |

## Apps and drivers

InterLeave sits between your app and Postgres, so the app's language and ORM do not matter, as long as the app uses a normal Postgres driver. These were tested:

| App | Stack | Result |
|---|---|---|
| `examples/vulnshop` | Python, FastAPI, psycopg 3 | 4 planted race bugs found, 3 safe twins called safe, every run |
| Medusa 2.12.2 | Node.js, MikroORM | Found the known promo code race (CVE-2025-69871); 2.18.0, which fixes it, comes out clean |
| Saleor | Python, Django | Ran end to end with `interleave run` |
| Gitea | Go | Ran end to end with `interleave run`; 1 false alarm (see below) |
| Mastodon | Ruby on Rails | Ran end to end with `interleave run` |
| Spree | Ruby on Rails | No real race (its checkout locks correctly), but InterLeave reported 7 false alarms (see below) |
| Conduit (RealWorld) | Node.js, Prisma | 3 suspects, all safe |

Bugs found in these apps are reported privately to their maintainers first, and are not described here until they are public.

The test suite also drives the proxy with `psql`, `pgbench` and psycopg, over both the simple and the extended query protocol (the one ORMs use).

Your app must:

- **Speak HTTP/1.1.** The recorder is an HTTP proxy. REST and GraphQL work (GraphQL requests are named and paired by operation). gRPC and WebSockets do not.
- **Start from one shell command** (`app.command`) and **read its database address from `DATABASE_URL`**. If it reads another variable, map it in the command: `command: DB_URL=$INTERLEAVE_DATABASE_URL npm start`.
- **Serve two requests at the same time, each on its own database connection.** A pool of one connection, or one single-threaded worker, makes request B wait behind request A, so no race can happen. The gate then times out and the verdict is "inconclusive". Give the pool at least 2 connections; for Ruby or Python apps with a global lock, run at least 2 workers.
- **Not require TLS to the database.** InterLeave's proxy answers "no TLS" to the app. Use `sslmode=disable` (or `prefer`) in the app's database URL. `sslmode=require` fails.

## What InterLeave cannot find

InterLeave finds one kind of bug well: **two HTTP requests that each read a row, decide in app code, then write, so that both pass a check that only one should pass.** It cannot find:

- **Bugs that need three or more requests at once.** InterLeave forces two. If your limit is 5, set up the test data with 4 already used, so two requests are enough to break it.
- **Races outside Postgres:** in Redis or another cache, a queue, background jobs, files, or calls to other services.
- **Races between two different endpoints**, such as "cancel order" against "pay order". InterLeave pairs a request with a second copy of itself, or with another recorded request of the same route (same method and path, other ids). For anything else, name the pair by hand with `pair_with` in `scenario.yaml` (see the README).
- **A bug that changes only columns InterLeave leaves out of the compare.** It runs the requests one after the other two times and ignores every column that differs between those two runs (random tokens, for example). It also always ignores ids from a sequence or identity, and every `timestamp`, `timestamptz`, `time` and `timetz` column, even when the two runs agree. So a lost update that changes only an `updated_at` column is called safe. (A plain `date` column is compared like any other.) Write an invariant for anything you care about.
- **A race inside one SQL statement.** The gate can hold only between two messages, not inside one statement. An atomic `UPDATE ... WHERE stock > 0` does the check and the write in one step, so InterLeave does not list it. A statement such as `INSERT ... SELECT ... WHERE NOT EXISTS` can still race (two of them can both see "not there"); InterLeave lists it, but says "inconclusive: not attacked", because it cannot hold between the read and the write. Check those by hand, or add a unique constraint.

## False alarms

A "race bug" needs proof, but the proof can be wrong when the data differs for a reason that is not a race. Seen on real apps:

- **Job and cache tables in Postgres.** Spree keeps its job queue in Postgres (Solid Queue). In the gated run the jobs were queued in another order, so rows pointed to other job ids. InterLeave ignores ids that come from a sequence, but not columns that point to those ids. All 7 Spree reports were this kind.
- **Work after the answer.** Gitea writes notifications from a background queue a moment after the request has answered. Those rows landed in the gated run and not in the serial runs.

What to do: check each finding by hand before you report it (InterLeave's report gives the read, the write and the tables that differ), and write invariants. A broken invariant is much stronger proof than "the data differs". If your app has a job queue, turn its background workers off for the run.

## When the answer is "inconclusive"

InterLeave says "race bug" only with proof: an invariant breaks, or the data differs from every order of running the requests one after the other. When it cannot get proof, it says "inconclusive" and gives the reason. Common reasons:

- **One after the other, the app answers 500.** Some apps refuse the second request with a server error, not a 4xx. InterLeave does not trust a baseline with a server error.
- **The bad order was not forced.** The second request never reached the same read: the app served it on the same connection, or it waited in the app before it touched the database.
- **The app sends statements in a pipeline** (several statements before it reads an answer, like pgx batches). The gate holds a connection only at the start of a batch, never inside one, so it may not hold at all.
- **An invariant is false even one after the other.** Fix the invariant or the test data first.

An inconclusive result does not fail the run: the exit code is 1 only for a proved race bug.

## Recording and replay

- **Requests are replayed as recorded.** InterLeave sends each recorded request several times, with the same headers and body. Login tokens that expire within minutes, CSRF tokens and one-time nonces can make the replay fail. Use a long-lived test token.
- **Recorded one at a time.** The record command must send its requests to `$INTERLEAVE_URL`, and InterLeave sends them to the app one at a time, so it knows which SQL belongs to which request. SQL from background work while no request runs is skipped.
- **Each suspect costs several runs.** For each suspect, InterLeave resets the data and runs the requests one after the other two to four times, then once through the gate. vulnshop takes about 4 seconds. Medusa's checkout took 8.5 minutes.

## Safety limits

InterLeave changes your data on purpose. Before it changes anything, it checks:

- The database is on this computer or a private network (Docker counts).
- It is under 1 GB, and no table has more than about 100,000 rows. The row check uses Postgres's own row estimate, so a table that was never analyzed counts as 0 rows and can slip through; the 1 GB check is exact.
- The login is a Postgres **superuser** (InterLeave needs one to save and restore the data). The app gets the same login through the proxy. Run `interleave init` again after you fill in `interleave.yaml`: that second run checks the login (the first run only writes the file). `interleave run` finds out only when it first saves the data, after the app has started, so if the login is not a superuser, it stops there, and what the app wrote at startup stays.

For a throwaway copy that fails a check, set `confirm_test_database: true`. **Never point InterLeave at production.** The README's [Safety](../README.md#safety) section says how the data comes back after a run.
