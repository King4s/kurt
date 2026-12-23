//! Optimistic supersession delegated to Fang-proved `fang_kernel::next_supersede_version`.

use crate::fang_kernel;
use crate::policy::BrainError;

pub fn supersede(current: u32, expected: u32) -> Result<u32, BrainError> {
    let next = fang_kernel::next_supersede_version(current, expected);
    if next == 0 {
        return Err(BrainError::VersionConflict { expected, current });
    }
    Ok(next as u32)
}
