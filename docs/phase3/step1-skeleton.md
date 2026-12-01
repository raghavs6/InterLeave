# Phase 3, step 1: the `interleave record` skeleton

Part of the phase 3 plan: [`../phase3-plan.md`](../phase3-plan.md). Decisions: D-075, D-076, D-077 in [`DECISIONS.md`](../../DECISIONS.md).

**What it does.** It adds a second subcommand, `interleave record`. For now it runs exactly the SQL proxy from phase 1, with the same flags. The HTTP half comes in step 2.

**Why it matters.** Every later step of this phase adds to `record`. This step gives it a name, a flag set and a test that runs the real binary. So step 2 adds only the HTTP part, and we know that any failure comes from that part. (Same idea as D-020: build the path first, then the clever part.)

## Design decisions

- **`record` takes the proxy's flags, with the same names and defaults (D-076).** In Rust, `RecordArgs` holds a `ProxyArgs` field marked `#[command(flatten)]`. *Flatten* tells clap: "put that struct's flags directly on this command". So `interleave record --listen ... --upstream ... --trace ...` works like `interleave proxy`, and both commands share one definition. The HTTP flags (`--http-listen`, `--app`) come in step 2, where they are used.
- **`main.rs` moves the proxy code into `run_proxy(args)`.** Both commands call it. The code inside is unchanged; it only moved into a function.

```text
main()
 ├─ Command::Proxy(args)  ─> run_proxy(args)
 └─ Command::Record(args) ─> run_proxy(args.sql)      (step 2 adds the HTTP proxy here)
```

**A Rust detail.** With only one subcommand, `let Command::Proxy(args) = cli.command;` was always true. With two, it can fail, so Rust needs `let ... else { panic!(...) }` in the tests. `let-else` means: "match this pattern; if it does not match, run the `else` block, which must leave the function". In a test a panic is the right way to leave.

## The check (written first)

1. clap tests: `record` with no flags gives the proxy's defaults; `record` reads `--listen`, `--upstream`, `--trace`, `--startup-timeout`.
2. The existing signal test now takes the subcommand as an argument. `record_runs_the_sql_proxy` starts the real binary as `interleave record`, runs 3 statements with `psql`, keeps one connection open, sends SIGINT, and checks: clean exit, the open connection closed, and the trace holds exactly `SELECT 1`, `SELECT 2`, `SELECT 3`.
3. All earlier tests still pass.

## Result

- `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`: clean.
- `cargo test`: 66 tests pass (2 new clap tests, 1 new binary test), against Postgres 16.
- **Broken on purpose:** with `Command::Record(_args) => Ok(())` (record does nothing), `record_runs_the_sql_proxy` failed: the binary exited without printing its address. With the real line back, it passed.
