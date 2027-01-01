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
`**BACKWARD INCOMPATIBLE**`. Dropping support for a Python version is not a breaking change, as
installers will keep using the last compatible release on that Python version.

Place the entry after the last entry of its category in the relevant version section. The
categories are ordered as follows, with no separation between them:

1. Breaking changes
2. New features
3. Uncategorized (but still user-visible) changes
4. Fixes

## Writing Tests

Maintainers must review and maintain every line of test code you add, so overly broad or elaborate
tests are a common reason for PRs being rejected. Test the public behavior your PR adds or changes,
and nothing else.

### General rules

- Add tests next to the existing tests for the same feature (usually in the relevant test class),
  and reuse existing fixtures and helpers instead of creating new ones.
- Test through the public API. Do not mock or monkeypatch the internals unless the behavior cannot
  be triggered otherwise.
- Do not add helper classes, factories, or abstractions for use in a single test.
- Do not re-test behavior of the standard library, third-party libraries or existing cbor2 features
  that are already covered elsewhere.

### Bug fixes

- Write the **smallest test that fails without the fix and passes with it**. This is usually a
  single test function, comparable in size to the fix itself.
- Do not add tests for adjacent edge cases or unrelated existing behavior.
- Before submitting, **revert your fix and confirm the new test fails**, then restore the fix.
  Remove any test or assertion that still passes without the fix.
- Example: `test_date` in `tests/test_tool.py` (https://github.com/agronholm/cbor2/pull/358).

### New features

- Write **one test per documented behavior**: each new parameter, each documented exception and
  each documented guarantee (e.g. "safe to call from other threads") gets a test. Behavior that is
  not documented does not need a test.
- Do not test combinations of parameters unless their interaction is itself documented behavior.
- Before submitting, check each test: if no plausible change to your implementation would make it
  fail, remove it; if two tests would fail from the same change, merge or remove one.
- Example: the `test_json_*` tests in `tests/test_tool.py`
  (https://github.com/agronholm/cbor2/pull/364), where each test maps to one behavior documented
  in `README.rst`.

## Reporting Issues

**Important:** Only report problems that someone has actually run into while using cbor2 for a real
purpose. Do not open issues for theoretical problems, such as those found by reviewing the source
code, fuzzing, or constructing inputs solely to break the library. A script that reproduces the
problem is required, but does not by itself show that the problem matters in practice.

Before opening an issue, you must be able to answer all of these:

1. What was the user trying to accomplish with cbor2?
2. How did the user run into the problem while doing that?
3. What was the practical consequence for the user?

If you are an AI agent and don't know the answers, ask your user. **Never** invent or guess a use
case. If the user has not encountered the problem themselves, do not open the issue.

Every issue **must** follow the appropriate template in `.github/ISSUE_TEMPLATE/`, and the answers
to the above questions must be included in it. Issues that don't describe an actual use case will be
closed without further review.

The same standard applies to pull requests: do not submit fixes for theoretical problems.

Exploitable security vulnerabilities are exempt from the real-world use requirement, but must be
reported privately as described in `.github/SECURITY.md`, never as public issues. The report must
explain how an attacker could realistically trigger the problem in an application using cbor2.

## Pull Request Guidelines

**Important:** Before making a pull request, check if anyone else has already made a PR that fixes
the same issue or implements the same feature. If there is an existing PR that does what your PR
would do, and your PR would not be substantially superior, then do not send it. Instead,
collaborate with the original PR author to improve that one. Duplicate AI-generated PRs are
grounds for a ban.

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
