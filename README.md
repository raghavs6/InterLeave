# InterLeave

InterLeave finds race bugs in web backends that use Postgres. It makes each bug happen on every run, not one run in 50. You do not change your app's code.

## The problem

A shop app has a coupon, `SAVE10`, that a customer can use one time only. The redeem request reads the coupon ("is it used?"), sees "no", and then saves the redemption. If two requests read at the same moment, both see "no". The coupon is used two times.

Tests rarely catch this. The bad timing is a few milliseconds wide, so it happens only sometimes.

## The solution

InterLeave is a proxy: a middleman between your app and Postgres. Your app connects to InterLeave as if it is the database. You change only the database port.

Because it sits in the middle, InterLeave can hold one transaction. It holds request A right after its read, and lets request B read too. Now both requests have seen "not used". The bug happens every time.

If your code is safe (for example it uses `SELECT ... FOR UPDATE`), request B waits for A's lock. InterLeave sees the wait and lets A go.

**Use a test database only. Never point InterLeave at production.**

## Quick start

You need your app, a Postgres **test** database, and a way to send your app some requests (API tests, a script, or curl).

**1. Install.** Build it (needs Rust, a C compiler and libclang), or download a binary from the [releases](https://github.com/raghavs6/interleave/releases) page once one is published:

```sh
cargo install --locked --git https://github.com/raghavs6/interleave interleave
```

**2. Describe your app.** In your app's folder:

```sh
interleave init        # writes interleave.yaml, with comments
```

Fill in four things:

```yaml
version: 1
database: postgres://postgres:${PGPASSWORD}@127.0.0.1:5432/shop_test   # a superuser login to the TEST database
app:
  command: npm start             # InterLeave starts your app, with DATABASE_URL pointed at its proxy
  address: 127.0.0.1:3000        # where your app listens
record: npm run api-tests -- --base-url $INTERLEAVE_URL   # sends the requests to check
invariants:                      # optional: SQL that must stay true
  - SELECT count(*) <= 1 FROM redemptions WHERE code = 'SAVE10'
```

`${NAME}` is read from the environment, so the password can stay out of the file.

**3. Check.** Run `interleave init` again. It changes nothing; it checks each setting and says in plain words what to fix:

```text
  ok  logged in to the database at 127.0.0.1:5432
  ok  it looks like a test database
  FIX the app command "npm" is not found; run `interleave` in your app's folder, or fix app.command
```

**4. Run.**

```sh
interleave run
```

InterLeave starts your app, records the requests, finds the suspects, and attacks each one. It prints one line per suspect and ends with one plain sentence, such as `RESULT: InterLeave found 1 race bug. When two of these requests run at the same time, the app saves a wrong result: POST /redeem`. It writes `interleave-out/report.md`, and puts your data back the way it found it. The exit code is 1 if it proved a race bug, 0 if not, and 2 if something went wrong, so `interleave run` works as a CI step.

A complete example is in [examples/vulnshop](examples/vulnshop): `interleave run` there finds all 4 planted bugs, calls 3 fixed twins safe, and does not even list the fourth (it has no read-then-write).

## Safety

InterLeave changes your data on purpose, many times. These guards keep that away from data you care about:

- **Test databases only.** Before it changes anything, InterLeave checks that the database is on this computer or a private network (Docker counts), is under 1 GB, and has no table over about 100,000 rows (Postgres's own row estimate, so a table that was never analyzed can slip through). If not, it stops and says why. For a throwaway test copy that fails a check, add `confirm_test_database: true`. Never point it at production.
- **Your data comes back.** It saves the data once your app has started (so what the app itself writes at startup, such as migrations, stays) and puts it back at the end, also after Ctrl-C. If the run is killed hard (`kill -9`, a power cut), the next run finds the saved copy and puts the data back first. Do that with this version: an older InterLeave does not know the saved copy and would overwrite it. It refuses to put the copy back if a role other than a superuser could have changed it (it owns or can write the `interleave_snapshot` schema, or is a member of `pg_write_all_data`); then it stops and changes nothing, so you can check the copy, restore by hand, and drop the schema.
- **Use test keys.** Recorded requests are replayed many times. If your app sends email, SMS or payments, start it with test or sandbox keys, never live ones.
- **Secrets stay out of git.** The out folder holds request bodies and login tokens, so InterLeave puts a `.gitignore` in it. It does not when the folder already has a `.gitignore` or is your current folder; then make sure git ignores the recordings yourself. Use `${NAME}` in `database:` for the password.

## Architecture

![InterLeave architecture: the app talks to Postgres through the InterLeave proxy, which runs three steps: record, analyze, attack](docs/images/architecture.svg)

`interleave run` does all four steps. Each step is also its own command (`record`, `analyze`, `attack`), for when you want to look at or edit the files in between.

1. **record**: InterLeave sits in front of your app and your database. It lets your requests through one at a time and tags each SQL statement with the request that sent it.
2. **analyze**: It finds each request that reads a table and later writes the same table. These are the suspects.
3. **attack**: It sends two copies of each suspect at once (or two different requests, if you pair them by hand: see below). The gate holds copy A just before its write until copy B has read. The gate always lets go: when B reaches the same write, when B waits on A's lock, or after a timeout. So a test never hangs.
4. **verdict**: For each suspect, it resets the data, runs the two copies one after the other, then together through the gate, and compares. It says "race bug" only with proof: an invariant broke, or the data differs from one after the other. The report names the endpoint, the read, the write and a likely fix, and the exit code is 1.

## Pairing two different requests

Two copies of one request cannot find every bug. Some apps lock the request itself (Medusa locks a cart while it checks out), and some bugs need two different rows (two doctors who both leave the on-call rota). So record both requests: if two copies are not a race, InterLeave also pairs the request with another recorded request of the same route (same method and path, other ids or values), such as `/oncall/leave?doctor=1` with `/oncall/leave?doctor=2`. For GraphQL, where every request goes to one URL, the pair must also run the same operation (the root field of the query, such as `checkoutComplete`), and reports name it: `POST /graphql/ checkoutComplete`.

You can also name the pair by hand in `scenario.yaml` (with `interleave attack`): add `pair_with` to one of the two requests.

```yaml
- id: 3
  pair_with: 6        # in the attack, request 6 is copy B
  method: POST
  path: /store/carts/cart_1/complete
```

For a pair, InterLeave runs A then B two times and B then A two times, because the two orders can end differently (cart 1 or cart 2 gets the order). It says "race bug" only if the gated run matches neither order. One bug can show up under many suspects of the same request, so the report groups them into one finding.

## Research

InterLeave builds on this paper:

Todd Warszawski and Peter Bailis. **"ACIDRain: Concurrency-Related Attacks on Database-Backed Web Applications."** In *Proceedings of the 2017 ACM International Conference on Management of Data (SIGMOD '17)*. ACM, 2017. https://doi.org/10.1145/3035918.3064037

The paper found these race bugs in real open-source shop apps. InterLeave turns the idea into a tool that forces each bug on every run and works in CI.

## License

Apache License 2.0. See [LICENSE](LICENSE).
