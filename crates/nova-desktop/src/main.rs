#![cfg_attr(windows, windows_subsystem = "windows")]

mod columns;
mod controller;
mod detail;
mod filters;
mod graph;
mod history;
mod layout;
mod limit;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod menu;
mod metadata;
mod paging;
mod preview;
mod rows;
mod shield;
mod system;
mod view;
#[cfg(windows)]
mod windows;

fn main() {
    #[cfg(target_os = "linux")]
    linux::run();
    #[cfg(target_os = "macos")]
    macos::run();
    #[cfg(windows)]
    windows::run();
}
