# HaxRun

[![CI](https://img.shields.io/github/actions/workflow/status/Haxrox/HaxRun/ci-gate.yml?style=flat-square&logo=githubactions&logoColor=white&label=CI)](https://github.com/Haxrox/HaxRun/actions/workflows/ci-gate.yml)
[![Latest release](https://img.shields.io/github/v/tag/Haxrox/HaxRun?sort=semver&style=flat-square&label=release)](https://github.com/Haxrox/HaxRun/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg?style=flat-square)](LICENSE)

HaxRun is a local command and build runner with a terminal dashboard. It can run a command directly or read named jobs and their dependencies from an INI file.

CI checks Rust formatting with rustfmt, lints with Clippy, and runs the test suite through the shared [HaxGHA preflight](https://github.com/Haxrox/HaxGHA/blob/preflight-v1.0.1/.github/workflows/reuse-preflight.yml) and [CI gate](https://github.com/Haxrox/HaxGHA/blob/ci-gate-v1/.github/workflows/reuse-ci-gate.yml) workflows. To create a GitHub release, run the **Release** workflow from `main` and choose a version bump. The workflow calculates the next version, updates `Cargo.toml` and `Cargo.lock` on `main`, builds that commit, and creates a GitHub release with the binaries. It then publishes the crate version to crates.io. The `CARGO_REGISTRY_TOKEN` repository secret is required for publishing.

To enable publishing, sign in to [crates.io](https://crates.io), create an API token from [your account page](https://crates.io/me), and add it to this repository under **Settings → Secrets and variables → Actions** as `CARGO_REGISTRY_TOKEN`.

## Install on Linux

Install Rust and Cargo, then run the installer from a checkout of this repository:

```sh
./install.sh
```

The script runs `cargo install --path . --locked --force` to install or replace the existing `haxrun` binary. Cargo installs it under its configured binary directory (normally `~/.cargo/bin`); make sure that directory is on your `PATH`.

## Run commands

Use `--` to pass a command and its arguments directly to HaxRun:

```sh
haxrun -- cargo test
haxrun -- npm test
```

Use `--cmd` to run one or more shell commands. Commands run in parallel by default; use `--sequential` to run them in order:

```sh
haxrun --cmd "cargo fmt --check" --cmd "cargo test"
haxrun --sequential --cmd "make clean" --cmd "make"
```

Other useful invocations:

```sh
haxrun --help                    # Show all options
haxrun --show                    # Reopen the dashboard for this terminal
haxrun --no-ui -- cargo test     # Run in the foreground without the dashboard
haxrun -n 3 -- cargo test        # Repeat a command three times
```

## INI job files

By default, HaxRun reads `./haxrun.ini`. Each section other than `[shared]` defines a job and must have a `CMD`. `DEPS` lists jobs that must finish first. `RUNDIR` is relative to the INI file's directory; `INPUTS` and `OUTPUTS` are relative to that job's `RUNDIR` unless they are absolute. Declaring inputs and outputs lets HaxRun reuse successful job results when the command, inputs, dependencies, and outputs are unchanged.

This `haxrun.ini` builds the current Rust project before running its tests:

```ini
[shared]
ROOT = .

[build]
CMD = cargo build --release
RUNDIR = $ROOT
INPUTS = Cargo.toml Cargo.lock src/
OUTPUTS = target/release/haxrun

[test]
DEPS = build
CMD = cargo test
RUNDIR = $ROOT
CACHE = false
```

Run either job by name. Dependencies are included automatically:

```sh
haxrun build
haxrun test
haxrun -f haxrun.ini --sequential build test
```

Use another INI filename with `-f`:

```ini
# lint.ini
[lint]
CMD = cargo fmt --check
CACHE = false
```

```sh
haxrun -f lint.ini lint
```

Jobs can also use `REPEAT`, `FAIL_FAST`, `CACHE`, and `IF`. `IF` accepts a Rhai expression, such as `IF = true`; prefix a command with `script:` to run it as an external predicate. Commands receive `HAXRUN_TARGET`, `HAXRUN_ITERATION`, and `HAXRUN_TOTAL`. External `script:` predicates also receive `HAXRUN_FLOW_METADATA`, the path to their JSON context file.

## Optional shell aliases

HaxRun does not change shell configuration. If you want shortcuts, add aliases like these to your shell startup file (for example, `~/.bashrc` or `~/.zshrc`):

```sh
alias r='haxrun'
alias rs='haxrun --show'
alias run='haxrun'
alias run-s='haxrun --show'
```
