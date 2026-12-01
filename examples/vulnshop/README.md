# vulnshop

A tiny shop app with race bugs planted on purpose. It is the test target for InterLeave (phase 2, see `docs/phase2-plan.md`).

**Use a test database only. Never point vulnshop or InterLeave at production.**

```sh
pip install -r requirements.txt

# Start the proxy (from the repo root), then the app, pointed at the proxy:
cargo run -p interleave -- proxy --listen 127.0.0.1:6432 --upstream 127.0.0.1:5432
python reset.py --template        # build vulnshop_template and a fresh vulnshop (direct to Postgres)
DATABASE_URL=postgresql://postgres@127.0.0.1:6432/vulnshop uvicorn app:app --port 8000

curl localhost:8000/health    # {"ok":true}; trace.jsonl shows BEGIN, SELECT 1, COMMIT
```
