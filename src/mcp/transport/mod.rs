pub(super) mod stdio;

// No HTTP entry point until remote authentication and session ownership are enforced.
#[cfg(test)]
mod http;
