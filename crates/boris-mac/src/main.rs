//! Boris for macOS — a native reader for your Nostr reading list.

mod app;
mod audio;
mod library;
mod paper;
mod pagetint;
mod pdf;
mod qr;
mod render;
mod signin;

fn main() {
    app::run();
}
