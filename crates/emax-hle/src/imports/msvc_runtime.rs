//! Rows for the MSVC C++ runtime DLLs (`vcruntime*`, `msvcp*`, `concrt*`) and direct `ucrtbase` imports, the census
//! family `msvc_runtime`. Empty until a slice reviews them: every such import keeps the unknown-import trap.
//! `family_ownership` in `mod.rs` checks that every row here names one of those DLLs.

use super::RuleTable;

pub(super) static ROWS: RuleTable = RuleTable(&[]);
