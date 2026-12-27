# Contributing

## Development

Build the debug or release binary from the repository root:

```bash
cargo build
cargo build --release
```

Run offline tests:

```bash
cargo test --workspace --features yolop-yep/schema
```

Live provider tests skip themselves when their key is missing. To run them,
supply the keys, for example through Doppler:

```bash
doppler run -- cargo test --test integration
```

Format and lint:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --features yolop-yep/schema -- -D warnings
```

Run an offline smoke test:

```bash
cargo run -- --provider llmsim -p "hi"
```

Run a live OpenAI smoke test:

```bash
doppler run -- cargo run -- --provider openai -p "list the files in this repo"
```

## Community

Please report vulnerabilities through [`SECURITY.md`](./SECURITY.md). Project
participation is covered by [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md).
