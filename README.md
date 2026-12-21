# caim

Matching for `cai` (letter `m` of `corbet-ai`).

## What it does

- Strict `v/`/`a/`/`p/` loader and cross-validation (`Catalog::load`).
- Runtime derivation of executable offers (`model × vendor × account × access path × quota pools × price × zones`, never stored).
- Order contract (`Order`, `OrderType`, `PriceLimit`, `Zone`).
- Declared-order matching without ranking (`match_order`, `match_order_excluding`, `match_order_excluding_access`, `match_target_offer`, `offer_key_of`, `evaluate_pool_capacity`).
- Kinds vocabulary loader (`load_kinds_vocab`, `validate_kinds_vocab`, `filter_kinds_by_shape`).
- Fail-closed capacity: stale or missing observations grant no match except `unmetered` pools.

## Dependencies

`cai-s` comes from `corbet-ai/cais` and `cai-o` currently comes from `corbet-ai/cai` (pending `caio`).

## Build and checks

```sh
CARGO_TARGET_DIR="$PWD/target" cargo fmt --all -- --check
CARGO_TARGET_DIR="$PWD/target" cargo test --locked
CARGO_TARGET_DIR="$PWD/target" cargo clippy --all-targets --locked -- -D warnings
```
