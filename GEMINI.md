# GEMINI.md: what the PR reviewer checks

Loaded by the Gemini reviewer (`.github/workflows/gemini-review.yml`, command `/interleave-review`). The project and its rules are in `AGENTS.md`.

InterLeave is a Rust proxy between a web app and Postgres (wire protocol). The two worst bugs here: bytes between app and Postgres get corrupted, or a test hangs forever. Look for those first.

## Bugs to look for

**Network bytes**
- `unwrap()`, `expect()`, `panic!` or slice indexing on network bytes or user input (fine in tests).
- A length field used before it is checked (negative, too small, past the buffer or the limit).
- Code that assumes one read is one whole message.
- A message forwarded, dropped or reordered by mistake.

**Async Rust**
- A lock guard held across `.await` when it is a `std` guard; blocking calls inside async code.
- A spawned task with no owner or no way to stop; a wait with no timeout or shutdown path.
- A `select!` branch that loses data when another branch wins.
- An error dropped (`let _ =`, `.ok()`) where the caller needs it.

**The gate (once it exists)**
- Holds only at a message boundary, never inside Parse/Bind/Execute/Sync.
- Every hold has a release: second read, lock wait (`pg_blocking_pids`), or hard timeout. Client or Postgres dropping mid-hold must clean up.

**Tests and project rules**
- Mocks instead of real Postgres and real drivers; real sleeps in timing unit tests; a test that passes without checking what it names; new behavior with no test.
- A new crate or a changed decision without a `DECISIONS.md` entry; an old entry rewritten.
- Hard-coded ports, timeouts or paths; new `unsafe`; anything that could point at a production database.

## Do not comment on

Formatting, lint or naming (CI runs `cargo fmt --check` and `cargo clippy -D warnings`), style preferences without a bug, and the Python test app beyond real bugs.
