# Contributing to LoopBuddy

## First PR

发布附件名称正确，内容却是目录或链接时，检查应该拒绝它。无需登录 WorkBuddy、签名或打包。

Use Python 3 and temporary files. A matching filename alone cannot establish that a release asset is usable. Check the entry type and keep a regular file as a positive control.

[#3 · Test release staging with a directory or symlink in place of an asset](https://github.com/Audrey-cn/loopbuddy/issues/3) · [All open starter tasks](https://github.com/Audrey-cn/loopbuddy/issues?q=is%3Aissue%20is%3Aopen%20label%3A%22good%20first%20issue%22)

From the repository root, run the existing tests before editing [scripts/test_release_assets.py](scripts/test_release_assets.py).

```sh
python3 -m unittest discover -s scripts -p test_release_assets.py
```

Check for a PR in progress, then add a focused test in a fork. Include the input, expected behavior, command and result in your PR. Use synthetic data and omit credentials and personal paths. English and Chinese are welcome.
