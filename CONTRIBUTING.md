# Contributing to LoopBuddy

## First PR

[Open starter tasks](https://github.com/Audrey-cn/loopbuddy/issues?q=is%3Aissue%20is%3Aopen%20label%3A%22good%20first%20issue%22) · [Example of an asset regression test](scripts/test_release_assets.py)

Check for a PR in progress before starting. Include the input, expected behavior, command and result in your PR. Use synthetic data and omit credentials and personal paths. English and Chinese are welcome.

## Local checks

Run these commands from the repository root. The UI uses Node's built-in test runner with simulated IPC. The CLI check starts a local listener in a temporary home. No WorkBuddy login, paid model or signing key is needed.

```sh
python3 -B -m unittest discover -s scripts -p 'test_*.py'
node --check ui/app.js
node --test scripts/test_panel.cjs
cargo test --locked --workspace --all-targets
cargo build --locked -p loopbuddy-cli
python3 -B scripts/check_cli.py target/debug/loopbuddy-cli
```

The optional [Dispatch compatibility test](scripts/dispatch/README.md) runs in separate checkouts. It runs the standard CLI with an isolated HTTP fixture as its local model.

When preparing a version, add a short plain-text summary to `scripts/release-notes/v<version>.txt`. The updater reads only the summary for that exact version. Smoke-test installer upgrades on each supported platform before publishing.

A manual **Release** run builds four platforms and checks the six installer upgrades against pinned v0.1.2 packages. To publish the exact accepted files, fast-forward main to that same commit and run **Publish verified candidate** on main with the successful Release run ID and the SHA-256 of its `SHA256SUMS.txt`. It checks both against the downloaded artifact and creates the release and tag using the workflow token. The separate tag-push flow rebuilds and rechecks packages. Use only one publication path per version.
