# Agent Guidelines for cbor2

## Project Overview

cbor2 is a Python library implementing the CBOR (Concise Binary Object Representation)
serialization format (RFC 7049 / RFC 8949). The core is written in Rust (via PyO3), with a
thin Python layer on top.

## Repository Layout

```
python/            Python source code (thin wrappers + CLI tool)
rust/              Rust implementation (encoder, decoder, types, utils)
tests/             pytest test suite
docs/              Sphinx documentation (RST)
.github/           CI workflows and PR template
```

## Development Setup

Check the minimum supported Python version in the `requires-python` field of `pyproject.toml`.

Build and install the project in editable mode, along with the test dependencies (requires
pip >= 25.1 for `--group` support):

```bash
pip install --group test -e .
```

The Rust extension is compiled during installation. It is **not** rebuilt automatically when
the Rust code changes, so re-run the above command after every change to the Rust code.

Set `RUST_BACKTRACE=1` and `RUSTFLAGS="--deny warnings"` when compiling Rust to match CI
behaviour.

## Running Tests

```bash
pytest                          # run the full test suite
pytest tests/test_decoder.py    # run a single file
coverage run -m pytest          # with Python coverage
tox -p                          # run the full multi-version matrix in parallel
```

The test suite uses `pytest` with `hypothesis` for property-based testing. The timezone
environment variable `TZ=America/New_York` is set in CI; keep this in mind for any
datetime-related tests.

To enable Rust code coverage during local testing (mirrors CI):

```bash
eval "$(cargo llvm-cov show-env --manifest-path rust/Cargo.toml --sh)"
pip install --group test -e .
coverage run -m pytest -v
cargo llvm-cov report --lcov --manifest-path rust/Cargo.toml --output-path coverage.lcov
```

## Code Style

The project uses **pre-commit** for linting, formatting and static type checking. Install the
hooks once with `pre-commit install`, and run `pre-commit run -a` to check everything.

Python code is formatted and linted with **Ruff** (line length 99) and type-checked with
**mypy** in strict mode. To run these tools individually:

```bash
ruff check --fix python tests   # lint + auto-fix
ruff format python tests        # format
mypy                            # type check (runs over python/ and tests/)
```

Rust code is formatted with `cargo fmt --manifest-path rust/Cargo.toml` and must compile
without warnings (`--deny warnings` in `RUSTFLAGS`).

## Rust / PyO3 Notes

- The Rust crate is at `rust/Cargo.toml`; the Python extension module name is `cbor2._cbor2`.
- All Rust code must be safe (no `unsafe` blocks). This is enforced by
  `#![forbid(unsafe_code)]` in `rust/lib.rs`.
- The build system is `setuptools-rust`.

## Type Stubs

`python/cbor2/__init__.pyi` contains type stubs for the `cbor2` package. Whenever user-visible
functions or classes are altered, the appropriate type stubs must be updated to match.

## Documentation

Documentation uses Sphinx with RST source files in `docs/`. Install the documentation
dependencies and build it with:

```bash
pip install --group doc -e .
sphinx-build -W -n docs build/sphinx
```

Alternatively, run `tox -e docs`.

The `-W` flag turns warnings into errors; `-n` enables nitpicky mode. Fix all warnings before
submitting.

Update `docs/` whenever behaviour changes or a new feature is added.

## Changelog

Every user-facing change (bugfix, new feature, behaviour change) requires a new entry in
`docs/versionhistory.rst`. Trivial changes (typo fixes, code reformatting) do not need one.

If there are no entries after the last release, start a new section with `**UNRELEASED**` as
the version header. An entry should look like this:

```rst
- Fix big bad boo-boo in the encoder
  (`#123 <https://github.com/agronholm/cbor2/issues/123>`_; PR by @yourgithubaccount)
```

If there is no linked issue, link to the pull request itself instead (add or update the entry
after the PR is created to get the PR number).

Breaking changes (as defined by Semantic Versioning 2.0) **MUST** be prefixed with
`**BACKWARD INCOMPATIBLE**`.

Place the entry after the last entry of its category in the relevant version section. The
categories are ordered as follows, with no separation between them:

1. Breaking changes
2. New features
3. Uncategorized (but still user-visible) changes
4. Fixes

## Pull Request Guidelines

Every pull request **must** follow the PR template in `.github/pull_request_template.md`. Do
**not** erase or replace the template contents — PRs that do so will be closed without review.

A properly filled-out PR contains:

1. **Changes section**: reference the related issue number, if applicable (e.g.
   `Fixes #123.`), and give a short description of what the PR changes and why.
2. **Checklist**: complete it where applicable (trivial changes may skip it):
   - **Tests**: add or update tests in `tests/` that would fail without the patch.
   - **Documentation**: update docs in `docs/` if behaviour changes or new features are
     introduced.
   - **Changelog**: add a new entry in `docs/versionhistory.rst` (see [Changelog](#changelog)).
