# InterLeave

InterLeave finds race bugs in web backends that use Postgres. It makes each bug happen on every run, not one run in 50. You do not change your app's code.

## The problem in one example

A shop app has a coupon, `SAVE10`, that a customer can use one time only. The redeem request reads the coupon ("is it used?"), sees "no", and then saves the redemption. If two requests read at the same moment, both see "no". The coupon is used two times.

Tests rarely catch this. The bad timing is a few milliseconds wide, so it happens only sometimes.

## How InterLeave works

InterLeave is a proxy: a middleman between your app and Postgres. Your app connects to InterLeave as if it is the database. InterLeave passes every message on to Postgres.

```text
your app ──SQL──> InterLeave (port 6432) ──SQL──> Postgres (port 5432, test copy only)
```

Because it sits in the middle, InterLeave can hold one message. It holds request A right after its read, and lets request B read too. Now both requests have seen "not used". The bug happens every time. InterLeave then checks the data and writes a report with the steps and a suggested fix.

If your code is safe (for example it uses `SELECT ... FOR UPDATE`), request B waits for A's lock. InterLeave sees the wait and lets A go. The report says "safe".

**Use a test database only. Never point InterLeave at production.**

## Status

Early. Nothing is ready to use yet.

- Done: project plan, rules, and decision log.
- Done: phase 1, a proxy that passes all traffic through and writes every SQL statement to `trace.jsonl`.
- Done: phase 2, [vulnshop](examples/vulnshop/), an example app with four planted race bugs and a safe twin for each, tested through the proxy.
- Done: phase 3, `interleave record`. It sits in front of your app too, lets one HTTP request through at a time, tags each SQL statement with the request that sent it, and writes the requests to `scenario.yaml`.
- Done: phase 4, `interleave analyze`. It reads a recording and lists each request that reads a table and later writes it: the suspects for the attack.
- In review: phase 5, `interleave attack` and the gate. It sends two copies of each suspect at once and holds the first before its write until the second gets there, so the bad order happens on every run.
- Later: the bug check, and reports. See the build plan in [PROJECT.md](PROJECT.md).

## Build and run (phase 1)

You need Rust (install it from https://rustup.rs) and a Postgres test database on port 5432.

```sh
# Build
cargo build --release

# Start the proxy: listen on 6432, send traffic to Postgres on 5432
cargo run --release -p interleave -- proxy --listen 127.0.0.1:6432 --upstream 127.0.0.1:5432

# In another terminal, connect through the proxy
psql -h 127.0.0.1 -p 6432 -U postgres -c 'SELECT 1'
```

The proxy writes one JSON line per statement to `trace.jsonl` (change it with `--trace`). Press Ctrl-C to stop it; it writes every queued line before it exits. Run `interleave proxy --help` for all flags.

To use it with your app, change only the database port in your app's settings, from 5432 to 6432.

## Record your app's requests (phase 3)

```sh
# Reset your test database first, so the recording starts from a known state.
interleave record --upstream 127.0.0.1:5432 --listen 127.0.0.1:6432 \
                  --app 127.0.0.1:8000 --http-listen 127.0.0.1:8080
```

Point your app's database at port 6432, and send your tests or clicks to port 8080 instead of 8000. Requests reach the app one at a time. Each line of `trace.jsonl` gets `"request": N`, and `scenario.yaml` lists request N (method, path, headers, body, status). Add invariants to it by hand. Press Ctrl-C to stop. The scenario is rewritten after every request, so a hard kill loses at most one. `scenario.yaml` keeps `Authorization` and `Cookie` headers as sent: do not commit it if they are real logins. Example: [examples/vulnshop/scenario.example.yaml](examples/vulnshop/scenario.example.yaml).

## Find the suspects (phase 4)

```sh
interleave analyze            # reads trace.jsonl and scenario.yaml, writes candidates.json
```

Run it in the folder where `record` wrote its files (or pass `--trace`, `--scenario`, `--out`). It needs no database. For each request that reads a table and later writes the same table, it prints the request, the table, and the statement after which the attack will hold it. `FOR UPDATE` and `SERIALIZABLE` are shown as labels, not dropped: only the attack can prove a request safe. A candidate is a suspect, not a bug, so the exit code is 0.

## Force the bad order (phase 5)

```sh
# Reset your test database first. Start the attack, then your app with its
# database port pointed at 6432 (the app's pool connects at start).
interleave attack --upstream 127.0.0.1:5432 --listen 127.0.0.1:6432 --app 127.0.0.1:8000
```

For each candidate in `candidates.json`, it sends two copies of the recorded request at once. The gate holds the first copy just before its write, and lets it go when the second copy reaches the same write, so both reads happen before either write. It also lets go if the second copy waits on the first one's lock (seen with `pg_blocking_pids`, over its own connection: `--monitor`), or after `--hold-timeout` (3 s). It prints the two answers and how the hold ended. It does not yet reset the data or judge the result; check your invariants by hand (phase 6 adds that). `--only N` attacks one candidate; `--spread-ms` starts the second copy later.

## Learn more

- [PROJECT.md](PROJECT.md): what InterLeave is, who it is for, what v1 includes, and the build plan.
- [AGENTS.md](AGENTS.md): how AI agents work in this repo.

## Research

InterLeave builds on this paper:

Todd Warszawski and Peter Bailis. **"ACIDRain: Concurrency-Related Attacks on Database-Backed Web Applications."** In *Proceedings of the 2017 ACM International Conference on Management of Data (SIGMOD '17)*. ACM, 2017. https://doi.org/10.1145/3035918.3064037

The paper found these race bugs in real open-source shop apps. InterLeave turns the idea into a tool that forces each bug on every run and works in CI.

## License

Apache License 2.0. See [LICENSE](LICENSE).
