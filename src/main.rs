#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod client;
mod config;
mod hotkeys;
mod protocol;

fn main() {
    app::run();
}
