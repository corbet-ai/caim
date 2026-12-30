# caim

Matching for `cai` (letter `m` of `corbet-ai`).

## What it does

- `v/`/`a/`/`p/` loader and cross-validation (`Catalog::load`). The files belong to other repositories and are read with `caiv`'s reader: an added field is passed over with a notice, one about zones, prices or rights (`serves` among them) refuses the file, and so does a newer `schema`. A field added inside an observer declaration is passed over with a notice too.
- An account with `off = { since, reason }` is never offered, not even when it is the only one: `match` skips it with that reason and `offers` leaves it out. A job that names it (`match_target_offer`) is served.
- Runtime derivation of executable offers (`model × vendor × account × access path × quota pools × price × zones`, never stored).
- The vendor files are read with `caiv`, their owner. Account, pool and kind-profile files may date their facts (`as_of`, `source`); `caim` accepts both and uses neither.
- An access that declares no `argv` leaves the launch to the harness card its `harness` names: an offer of it is runnable when that card has a launch for the model, and carries that launch's command, brief delivery, output and time limit.
- Order contract (`Order`, `OrderType`, `PriceLimit`, `Zone`).
- Declared-order matching without ranking (`match_order`, `match_order_excluding`, `match_order_excluding_access`, `match_target_offer`, `offer_key_of`, `evaluate_pool_capacity`).
- The same matching for a caller about to start something (`match_first`, `match_target`): a `Site` of the caller is asked about each candidate when its turn comes, first whether the offer can be used here, then what is left on its pools. The walk ends at the first offer that can be taken, with the decision a full walk comes to. So an order that the first free offer serves reads no quota at all; a plan's own quota command was measured at up to twenty seconds.
- Kinds vocabulary loader (`load_kinds_vocab`, `validate_kinds_vocab`, `filter_kinds_by_shape`).
- Fail-closed capacity: stale or missing observations grant no match except `unmetered` pools.
- Review pairing (`plan_review`): a reviewer from another maker family than every builder; Muse never reviews Muse-built work. A verdict passes only when its first line is exactly `LAND` (`is_land_verdict`).

## Dependencies

`cais`, `caio`, `caiv` and `caih` (the harness cards) come from their `corbet-ai` repositories, all rev-pinned git dependencies.

## Binary

The read-only `caim` binary exposes matching over declared `v/`/`a/`/`p/` directories without reserving slots, contacting providers, or fabricating observations. Live slot reservations stay in `cais`, observation readings stay in `caio`, and ranking stays outside `caim`.

Global options (accepted on every subcommand):

- `--vendors DIR` (default: `v`)
- `--accounts DIR` (default: `a`)
- `--profiles DIR` (default: `p`)
- `--json`

Commands:

- `caim check` — load and validate the catalogue, reporting vendor, account, kind, and derived offer counts.
- `caim offers [--kind K] [--tier T]` — print derived offers (one line per offer, or a JSON array with `--json`).
- `caim review --builder NAME [--builders a,b,c] --tier routine|critical|neon` — print the review pairing plan (`assign reviewer=… tier=…` or `refused reason=…`, or JSON with `--json`). Exits `0` whenever a plan is produced, including `refused`; contacts no reviewer and takes no slot.
- `caim match --kind K [--tier T] [--type now-any-tier|this-tier-wait|deadline-then-upgrade] [--zone public|private|confidential] [--price-limit free-only|included-only|any|max:N] [--deadline RFC3339] [--tools] [--min-context N] [--state-dir DIR] [--now EPOCH]` — evaluate an order dry-run with no observations and a read-only ledger snapshot (never creates or mutates `--state-dir`). Exits `0` whenever a plan is produced (including `wait` and `no_eligible`).

## Build and checks

```sh
CARGO_TARGET_DIR="$PWD/target" cargo fmt --all -- --check
CARGO_TARGET_DIR="$PWD/target" cargo test --locked
CARGO_TARGET_DIR="$PWD/target" cargo clippy --all-targets --locked -- -D warnings
```
