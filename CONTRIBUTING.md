# Contributing

Bug reports and fixes are welcome.

## Reporting a bug

Open an issue with the file or address that fails, if you can share it, what reelport did with it (the error text, or what looks or sounds wrong), your system and graphics card. Security problems go through [SECURITY.md](SECURITY.md) instead, not a public issue.

## Making a change

Clone [typeport](https://github.com/crisptech/typeport) beside this folder (see [docs/building.md](docs/building.md)), then:

```
cargo test --release
cargo build --release -p reelport
cargo clippy --release --all-targets -- -D warnings
```

The Python tests need the library built and `pytest` and `numpy` installed; run them from `python/`:

```
python -m pytest -q tests
```

and `ruff check .` from the top folder.

GitHub Actions runs `ruff`, `clippy` and the tests (Windows and Ubuntu) on every push and pull request.

- **Write from the format's specification**, never from another decoder's or player's source (the RFC 6716 and RFC 6386 reference code excepted), so reelport stays MIT.
- No third-party crates besides typeport.
- A damaged file must give an error, never a panic or a hang: check sizes and counts before using them, and add it to the mutation tests.
- Add a line to [CHANGELOG.md](CHANGELOG.md) for anything a user would notice.

## License

By contributing, you agree that your contribution is licensed under the [MIT License](LICENSE).
