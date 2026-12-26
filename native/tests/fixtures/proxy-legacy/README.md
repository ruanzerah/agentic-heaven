These files were written by `model-proxy` from commit
`8e86ba182fafa3c6d8864bbcf7d50c09893cc7da`. A loopback-only fake provider
reported one priced catalog model and returned usage for one unpriced chat
request in each of the default and `alpha` scopes. No real credentials or
provider traffic were used.

`upgrade_legacy_policy_and_state_and_verify_snapshot_rollback` uses these files
by default. To exercise rollback with live-generated state, build `model-proxy`
from that commit in a separate checkout with `cargo build --offline --locked
--manifest-path native/Cargo.toml --bin model-proxy`. Then run from the newer
checkout with the absolute path to the older binary:

```sh
MODEL_PROXY_ROLLBACK_BINARY=/path/to/old/model-proxy \
  cargo test --offline --locked --manifest-path native/Cargo.toml --test proxy \
  upgrade_legacy_policy_and_state_and_verify_snapshot_rollback -- --exact
```
