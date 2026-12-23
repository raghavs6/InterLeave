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

## Architecture

![InterLeave architecture: the app talks to Postgres through the InterLeave proxy, which runs three steps: record, analyze, attack](docs/images/architecture.svg)

1. **record**: InterLeave sits in front of your app and your database. It lets your requests through one at a time and tags each SQL statement with the request that sent it.
2. **analyze**: It finds each request that reads a table and later writes the same table. These are the suspects.
3. **attack**: It sends two copies of each suspect at once. The gate holds copy A just before its write until copy B has read. The gate always lets go: when B reaches the same write, when B waits on A's lock, or after a timeout. So a test never hangs.
4. **verdict**: For each suspect, it resets the data, runs the two copies one after the other, then together through the gate, and compares. It says "race bug" only with proof: an invariant broke, or the data differs from one after the other. The report names the endpoint, the read, the write and a likely fix, and the exit code is 1.

## Research

InterLeave builds on this paper:

Todd Warszawski and Peter Bailis. **"ACIDRain: Concurrency-Related Attacks on Database-Backed Web Applications."** In *Proceedings of the 2017 ACM International Conference on Management of Data (SIGMOD '17)*. ACM, 2017. https://doi.org/10.1145/3035918.3064037

The paper found these race bugs in real open-source shop apps. InterLeave turns the idea into a tool that forces each bug on every run and works in CI.

## License

Apache License 2.0. See [LICENSE](LICENSE).
