//! Rows for the extension API-set contracts (`ext-ms-*`), the census family `ext_ms`. Empty until a slice reviews
//! them: every such import keeps the unknown-import trap. `family_ownership` in `mod.rs` checks that every row here
//! names an `ext-ms-` contract.

use super::RuleTable;

pub(super) static ROWS: RuleTable = RuleTable(&[]);
