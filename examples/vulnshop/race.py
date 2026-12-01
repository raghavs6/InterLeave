"""Ungated baseline: how often does each planted bug happen with no gate? (D-073)

For each endpoint, each run: reset the data, send the same two requests at the same
moment, then check the invariant straight in Postgres. A run "fails" when the
invariant is false. The bug happens only by luck of timing.

    python race.py                       # 200 runs x 5 repeats, every endpoint
    python race.py --runs 50 --repeats 1 redeem buy
    python race.py --jitter-ms 20          # 2nd request starts 0..20 ms later

The app must be running (APP_URL, default http://127.0.0.1:8000), on database
vulnshop. Test database only, never production.
"""

import argparse
import os
import random
import threading
import time
import urllib.error
import urllib.request

import reset

APP_URL = os.environ.get("APP_URL", "http://127.0.0.1:8000")

# endpoint -> (the two requests, the invariant: SQL that returns one true/false)
PAIRS = {
    "redeem": (
        ["/redeem?code=SAVE10", "/redeem?code=SAVE10"],
        "SELECT count(*) <= 1 FROM redemptions WHERE code = 'SAVE10'",
    ),
    "redeem_safe": (
        ["/redeem_safe?code=SAFE10", "/redeem_safe?code=SAFE10"],
        "SELECT count(*) <= 1 FROM redemptions_safe WHERE code = 'SAFE10'",
    ),
    "buy": (
        ["/buy?product=1", "/buy?product=1"],
        "SELECT stock >= 0 AND stock + (SELECT count(*) FROM orders WHERE product_id = 1) = 1 FROM products WHERE id = 1",
    ),
    "buy_safe": (
        ["/buy_safe?product=2", "/buy_safe?product=2"],
        "SELECT stock >= 0 AND stock + (SELECT count(*) FROM orders WHERE product_id = 2) = 1 FROM products WHERE id = 2",
    ),
    "transfer": (
        ["/transfer?src=1&dst=2&amount=60", "/transfer?src=1&dst=2&amount=60"],
        "SELECT sum(balance) = 100 AND min(balance) >= 0 FROM accounts WHERE id IN (1, 2)",
    ),
    "transfer_safe": (
        ["/transfer_safe?src=3&dst=4&amount=60", "/transfer_safe?src=3&dst=4&amount=60"],
        "SELECT sum(balance) = 100 AND min(balance) >= 0 FROM accounts WHERE id IN (3, 4)",
    ),
    "oncall_leave": (
        ["/oncall/leave?doctor=1", "/oncall/leave?doctor=2"],
        "SELECT count(*) >= 1 FROM doctors WHERE shift = 'racy' AND on_call",
    ),
    "oncall_leave_safe": (
        ["/oncall/leave_safe?doctor=3", "/oncall/leave_safe?doctor=4"],
        "SELECT count(*) >= 1 FROM doctors WHERE shift = 'safe' AND on_call",
    ),
}


def post(path):
    """POST with no body; return the HTTP status code."""
    request = urllib.request.Request(APP_URL + path, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status
    except urllib.error.HTTPError as e:
        return e.code


def race(paths, jitter_ms):
    """Send both requests at the same moment: each thread waits at the barrier, then posts.
    With jitter_ms > 0, the second request first sleeps a random 0..jitter_ms ms, like two
    users who click at almost the same time."""
    barrier = threading.Barrier(len(paths))
    statuses = [None] * len(paths)
    delay = random.uniform(0, jitter_ms) / 1000

    def one(i):
        barrier.wait()
        if i == 1 and delay:
            time.sleep(delay)
        statuses[i] = post(paths[i])

    threads = [threading.Thread(target=one, args=(i,)) for i in range(len(paths))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return statuses


def measure(conn, name, runs, jitter_ms):
    """Run one endpoint `runs` times. Return (failures, count of each status pair)."""
    paths, invariant = PAIRS[name]
    failures = 0
    outcomes = {}
    for _ in range(runs):
        reset.reset_data(conn)
        statuses = tuple(sorted(race(paths, jitter_ms)))
        outcomes[statuses] = outcomes.get(statuses, 0) + 1
        (ok,) = conn.execute(invariant).fetchone()
        failures += not ok
    return failures, outcomes


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--runs", type=int, default=200, help="runs per repeat (default 200)")
    parser.add_argument("--repeats", type=int, default=5, help="repeats per endpoint (default 5)")
    parser.add_argument("--jitter-ms", type=float, default=0, help="random start delay of the 2nd request, 0..N ms (default 0)")
    parser.add_argument("endpoints", nargs="*", default=list(PAIRS), help="default: all")
    args = parser.parse_args()

    print(f"Start spread: 0..{args.jitter_ms:g} ms\n")
    print(f"| endpoint | failed runs per repeat (of {args.runs}) | average | range | HTTP status pairs | seconds |")
    print("|---|---|---|---|---|---|")
    with reset.connect("vulnshop") as conn:
        for name in args.endpoints:
            start = time.monotonic()
            counts = []
            outcomes = {}
            for _ in range(args.repeats):
                failed, seen = measure(conn, name, args.runs, args.jitter_ms)
                counts.append(failed)
                for k, v in seen.items():
                    outcomes[k] = outcomes.get(k, 0) + v
            avg = sum(counts) / len(counts)
            pairs = ", ".join(f"{a}+{b}: {n}" for (a, b), n in sorted(outcomes.items()))
            print(
                f"| {name} | {' '.join(map(str, counts))} | {avg:.1f} | {min(counts)}-{max(counts)} | {pairs} |"
                f" {time.monotonic() - start:.0f} |",
                flush=True,
            )


if __name__ == "__main__":
    main()
