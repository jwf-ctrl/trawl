#![deny(unnameable_types)]

pub mod attr;
mod base;
pub mod bench;
mod blob;
mod byid;
pub mod bytes;
pub mod client;
pub mod com;
pub mod content;
pub mod daemon;
pub mod diagnose;
pub mod document;
mod everything;
pub mod facts;
pub mod fold;
pub mod format;
mod grams;
mod index;
mod indexer;
pub mod ipc;
mod live;
mod matcher;
pub mod mcp;
pub mod memory;
mod names;
mod near;
mod ntfs;
pub mod paths;
mod plan;
pub mod protocol;
mod query;
mod range;
mod rank;
mod reach;
pub mod saved;
mod scan;
mod search;
pub mod setup;
mod store;
mod tags;
#[cfg(test)]
mod tests;
mod trace;
mod usn;
mod walk;
mod when;
pub mod win;

pub const SPEC: &str = include_str!("spec.txt");

pub fn launch_window(query: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("trawl-gui.exe");
    let mut command = std::process::Command::new(&exe);
    if !query.is_empty() {
        command.arg(query);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot open {}: {e}", exe.display()))
}
