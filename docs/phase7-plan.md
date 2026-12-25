# Phase 7 plan: what real apps need

**Phase goal (D-128, D-129):** the first real-app trial (Medusa 2.12.2, the promo code race CVE-2025-69871) showed that `main` could not prove a known bug. Fix the four causes, then prove the bug on Medusa 2.12.2 and find nothing on Medusa 2.18.0, which adds `FOR UPDATE`.

The trial's findings, the teaching brief and the diagrams are in the project files (`real-apps/medusa/`, `phase7/`).

## Words used in this file

| Word | Meaning |
|---|---|
| Fingerprint | pg_query's hash of a statement's shape. It ignores constants: `used = 1` and `used = 2` have the same fingerprint. |
| Pair | Request A and request B in the attack. By default B is a second copy of A. |
| Serial order | A then B, or B then A, one after the other. |
| Finding | One proved bug: every race candidate of one request pair. |

## Decisions

| Item | Decision |
|---|---|
| A: hold point | D-130: the gate matches the write by fingerprint plus occurrence; the analyzer counts occurrences by fingerprint too. `candidates.json` version 2 |
| B: pairs | D-131: a scenario request may name `pair_with: <id>`; then that request is copy B. Answers D-118 |
| C: verdict for pairs | D-132: two serial runs of A;B and two of B;A; a race only if the gated run matches neither order |
| D: report | D-133: race candidates of one request pair are one finding; the race count and the exit code count findings. `report.json` version 2 |

## Data shapes

`scenario.yaml`, a request (new field, written by hand):

```yaml
- id: 3
  pair_with: 6
  method: POST
  path: /store/carts/cart_1/complete
```

`report.json` version 2 (new parts):

```json
{
  "version": 2,
  "findings": [
    { "request": 3, "pair_with": 6, "method": "POST", "path": "...", "pair_path": "...",
      "candidates": [1, 3, 4], "suspects": ["cart", "promotion"],
      "tables_changed": ["order"], "invariants_failed": [], "fix": "..." }
  ],
  "candidates": [
    { "number": 1, "request": 3, "pair_with": 6, "pair_path": "...",
      "serial": [[200, 400], [200, 400], [200, 400], [200, 400]],
      "serial_orders": ["A then B", "A then B", "B then A", "B then A"], "...": "..." }
  ]
}
```

## The steps

```text
1. Gate and analyzer match by fingerprint      -> verify: unit tests (new constant matches,
                                                    other table or columns do not)          DONE
2. pair_with in the scenario; attack uses it   -> verify: load rejects a missing or self pair DONE
3. Both serial orders for a pair               -> verify: unit tests (other order = safe,
                                                    neither = race)                         DONE
4. One finding per request pair                -> verify: unit tests (grouping, both sides)  DONE
5. vulnshop end to end                         -> verify: /oncall/leave doctor 1 + 2 is a race
                                                    (write skew, 5 of 5); the SERIALIZABLE twin
                                                    is safe; phase 6 results unchanged       DONE
6. Medusa                                      -> verify: 2.12.2 gives 1 race bug from 8
                                                    candidates (exit 1); 2.18.0 gives 0      DONE
7. Attack the diff, PR, teaching brief
```

## Known limits

- B must reach a statement with the same fingerprint as A's write, as the same occurrence. If B's request runs that shape a different number of times first, the gate times out and the verdict is `inconclusive`, never a false race.
- A pair costs 5 resets per candidate instead of 3 (about 4 s per candidate on Medusa, with 133 tables).
- InterLeave cannot tell which of a finding's suspect tables holds the guilty read; the fix hint lists them all.
