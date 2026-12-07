//! Bounded host process execution and durable background shell results.

pub mod delivery;
mod executable;
pub mod manager;
pub mod runtime;
pub mod scheduler;
pub mod shell_profile;
pub mod tools;

fn js_trim(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() && ch != '\u{85}' || ch == '\u{feff}')
}
