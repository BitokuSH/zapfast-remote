//! Headless ZapFast server (stub).

fn main() {
    println!(
        "zapfast-server {} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        zapfast::remote::PROTOCOL_VERSION
    );
}
