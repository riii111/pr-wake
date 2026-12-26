# ast-grep

ast-grep checks repository source conventions. Rules live in `.ast-grep/rules/`; valid and invalid examples live in `.ast-grep/tests/`.

From the repository root, with the ast-grep version pinned in `.github/workflows/ci.yml`:

```sh
ast-grep test --skip-snapshot-tests
ast-grep scan
lefthook install # Enable the pre-commit hook (once).
```

The hook scans source files; CI runs both rule tests and the scan.

In Rust tests, leave a blank line between setup, action and assertions. The
`test-assertion-spacing` rule flags a top-level assertion after a statement when
the test has no blank line before any `assert!`, `assert_eq!` or `assert_ne!`.
It leaves assertion-only tests and the boundaries between individual steps to the author.

Checks use source syntax; they do not expand macros or resolve modules across files.
