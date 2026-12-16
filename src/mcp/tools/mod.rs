mod executions;
mod projects;
mod tickets_read;
mod tickets_write;
mod workers;
use super::contracts::Tool;
pub(super) fn all() -> impl Iterator<Item = &'static Tool> {
    [
        projects::TOOLS,
        tickets_read::TOOLS,
        tickets_write::TOOLS,
        workers::TOOLS,
        executions::TOOLS,
        super::equilibrium::TOOLS,
    ]
    .into_iter()
    .flatten()
}
