/// Large relay files are collections of independently retriable temporary objects.
pub const RELAY_PART_SIZE: u64 = 8 * 1024 * 1024;
pub fn relay_object(id: &str, part: u64) -> String {
    if part == 0 { id.to_owned() } else { format!("{id}-{part}") }
}

pub mod auth;
pub mod cli;
pub mod databases;
pub mod delegation;
pub mod schedule;
pub mod servers;
pub mod sync;
pub mod workspaces;
pub mod ws;

pub use auth::*;
pub use cli::*;
pub use databases::*;
pub use delegation::*;
pub use schedule::*;
pub use servers::*;
pub use sync::*;
pub use workspaces::*;
pub use ws::*;
