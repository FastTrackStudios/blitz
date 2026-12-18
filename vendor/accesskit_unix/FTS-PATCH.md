# accesskit_unix 0.24.0, patched

The crates.io release, with one method added: `GetRoleName` on the AT-SPI
`Accessible` interface (`src/atspi/interfaces/accessible.rs`). The adapter
answered `GetRole` and `GetLocalizedRoleName` but not `GetRoleName`, which
the AT-SPI spec has and clients read: cua checks an element is still there
with it, so every element read as gone and no click by element worked.

Consumers patch `accesskit_unix` to this folder (blitz's `[patch.crates-io]`,
and Studio's through this repository's git).
