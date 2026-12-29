# vulnshop

A tiny shop app with race bugs planted on purpose. It is the test target for InterLeave (phase 2, see `docs/phase2-plan.md`).

**Use a test database only. Never point vulnshop or InterLeave at production.**

```sh
pip install -r requirements.txt

export PGHOST=127.0.0.1 PGPORT=55432 PGUSER=postgres   # the repo's docker-compose.test.yml; PGPORT=5432 for your own local Postgres
# The manual steps on this page use several terminals: run this export in each one.
# Start the proxy (from the repo root), then the app, pointed at the proxy:
cargo run -p interleave -- proxy --listen 127.0.0.1:6432 --upstream 127.0.0.1:$PGPORT
python reset.py --template        # build vulnshop_template and a fresh vulnshop (direct to Postgres)
DATABASE_URL=postgresql://postgres@127.0.0.1:6432/vulnshop uvicorn app:app --port 8000

curl localhost:8000/health    # {"ok":true}; trace.jsonl shows BEGIN, SELECT 1, COMMIT
```

## The short way: `interleave run`

```sh
docker compose -f ../../docker-compose.test.yml up -d --wait   # a test Postgres on port 55432
export PGHOST=127.0.0.1 PGPORT=55432 PGUSER=postgres           # or PGPORT=5432 for your own local Postgres
pip install -r requirements.txt
python reset.py --template        # build the vulnshop database
interleave run                    # reads interleave.yaml in this folder
```

InterLeave starts the app, records the requests that `record_demo.py` sends, and attacks each suspect. It finds `/redeem`, `/buy`, `/transfer` and `/oncall/leave` (write skew, from doctors 1 and 2 together), calls the safe twins it tests safe (`/transfer_safe` writes in one statement, so it is not a suspect), and exits 1. The files are in `interleave-out/`. The sections below do the same steps by hand.

## Endpoints

| Bug kind | Racy | Safe twin (the fix) |
|---|---|---|
| Check-then-insert | `POST /redeem?code=SAVE10` | `POST /redeem_safe?code=SAFE10` (unique constraint) |
| Oversell | `POST /buy?product=1` | `POST /buy_safe?product=2` (`FOR UPDATE`) |
| Lost update | `POST /transfer?src=1&dst=2&amount=60` | `POST /transfer_safe?src=3&dst=4&amount=60` (atomic `UPDATE ... WHERE`) |
| Write skew | `POST /oncall/leave?doctor=1` (and `2`) | `POST /oncall/leave_safe?doctor=3` (and `4`) (SERIALIZABLE) |

## Tools

- `reset.py`: build the template, or make a fresh database from it. `reset_data()` resets in place while the app runs.
- `by_hand.py coupon|stock|transfer|oncall`: two sessions run the bad order one statement at a time, through the proxy. Proves each bug.
- `race.py`: the ungated baseline. Two requests at once, 200 runs x 5, invariant check after each run. `--jitter-ms N` spreads the start.
- `record_demo.py`: sends one request per endpoint to `interleave record` (phase 3).

## Record a scenario (phase 3)

```sh
python reset.py --template        # start from the seed state
cargo run -p interleave -- record --listen 127.0.0.1:6432 --upstream 127.0.0.1:$PGPORT \
    --app 127.0.0.1:8000 --http-listen 127.0.0.1:8080
DATABASE_URL=postgresql://postgres@127.0.0.1:6432/vulnshop uvicorn app:app --port 8000
python record_demo.py --url http://127.0.0.1:8080
# Ctrl-C the recorder: scenario.yaml has 10 requests (both doctors of each rota), each statement tagged
```

`scenario.example.yaml` is that recording, with the invariants from `race.py` added by hand.


## Find and prove the bugs (phases 4 to 6)

```sh
# Add the invariants to scenario.yaml (copy them from scenario.example.yaml), then:
cargo run -p interleave -- analyze             # writes candidates.json
python reset.py --template                     # the recording used up the coupons and stock
cargo run -p interleave -- attack --listen 127.0.0.1:6432 --upstream 127.0.0.1:$PGPORT \
    --app 127.0.0.1:8000 --db "host=127.0.0.1 port=$PGPORT user=postgres dbname=vulnshop"
DATABASE_URL=postgresql://postgres@127.0.0.1:6432/vulnshop uvicorn app:app --port 8000
# attack prints one verdict per candidate, writes report.md and report.json,
# puts the data back as it found it, and exits 1: /redeem, /buy, /transfer and
# /oncall/leave are race bugs; /redeem_safe, /buy_safe and /oncall/leave_safe
# are safe. /transfer_safe is not a candidate at all: it checks and writes in
# one UPDATE, so there is no read-then-write to attack.
```

Two copies of one doctor cannot break the rota, so `/oncall/leave` is a race only because the recording has doctor 2 too: the attack pairs doctor 1 with doctor 2 and finds the write skew (D-139).
