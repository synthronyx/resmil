# Contributing to resmil

Thank you for helping improve SVG animation parity!

## Reporting a rendering bug

The most helpful bug report includes:
1. The **smallest SVG** that reproduces the difference.
2. What you expected (or a browser screenshot).
3. The exact `resmil` command and version you ran.

## Local development

```bash
# Check workspace (CPU default)
cargo check --workspace

# Run unit tests
cargo test -p resmil-core -p resmil

# Build the CLI
cargo build --release -p resmil
```

## License

By submitting a pull request, you agree that your contribution will be licensed under `AGPL-3.0-only`.
