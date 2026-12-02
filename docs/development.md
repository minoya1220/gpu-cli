# Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI also runs `cargo deny`, gitleaks, shellcheck, ruff and actionlint at versions pinned in `.github/workflows/ci.yml` and `scripts/ci-tool.sh`. Tests never touch real cloud accounts; test paid behavior by hand on throwaway instances with a 5-minute deadline.
