# Contributing to ZeroFrame (`fpgames/ZeroFrame`)

Thank you for helping build an ultra-fast, open-source black-box game testing & desktop automation engine!

## Development Commands

```bash
# Run all unit & integration tests (uses deterministic MockPlatform, works on any OS)
cargo test --workspace

# Check macOS native build
cargo check --workspace --all-targets

# Cross-check Windows backend from macOS/Linux (requires `rustup target add x86_64-pc-windows-msvc`)
cargo check --target x86_64-pc-windows-msvc --workspace

# Run latency micro-benchmarks
cargo run --release -p zeroframe-cli -- bench --mock
```

## Licensing

All contributions are dual-licensed under `MIT OR Apache-2.0`. Please keep all code 100% clean-room (do not copy code from non-commercial or copyleft repositories).
