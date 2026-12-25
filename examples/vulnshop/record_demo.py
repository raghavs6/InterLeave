"""Drive vulnshop through `interleave record`: one request per endpoint.

Start `interleave record` and the app first (see README.md), and reset the
database before you record, so the recording starts from the seed state:

    python reset.py --template
    python record_demo.py --url http://127.0.0.1:8080

Each request goes one at a time (record mode lets one through at a time anyway).
Standard library only.
"""

import argparse
import os
import urllib.error
import urllib.request

# One call per endpoint, racy then safe, in the same order as the trace tests.
# The second doctor of each rota comes last: `interleave run` pairs two calls
# of one route with different values, which write skew needs (D-139).
PATHS = [
    "/redeem?code=SAVE10",
    "/redeem_safe?code=SAFE10",
    "/buy?product=1",
    "/buy_safe?product=2",
    "/transfer?src=1&dst=2&amount=60",
    "/transfer_safe?src=3&dst=4&amount=60",
    "/oncall/leave?doctor=1",
    "/oncall/leave_safe?doctor=3",
    "/oncall/leave?doctor=2",
    "/oncall/leave_safe?doctor=4",
]


def post(url):
    request = urllib.request.Request(url, method="POST", data=b"")
    try:
        with urllib.request.urlopen(request, timeout=10) as answer:
            return answer.status
    except urllib.error.HTTPError as answer:
        return answer.code


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    default = os.environ.get("INTERLEAVE_URL", "http://127.0.0.1:8080")
    parser.add_argument("--url", default=default, help="record mode's HTTP address (default: $INTERLEAVE_URL)")
    args = parser.parse_args()
    for path in PATHS:
        print(post(args.url + path), path)


if __name__ == "__main__":
    main()
