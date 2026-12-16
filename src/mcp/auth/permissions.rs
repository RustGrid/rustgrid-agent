use super::super::contracts::Access;

pub(crate) fn allowed(access: Access) -> bool {
    matches!(access, Access::Read)
}
