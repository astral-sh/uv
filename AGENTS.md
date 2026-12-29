- Read CONTRIBUTING.md for guidelines on how to run tools
- ALWAYS ensure that new tests use the same style as existing tests for all parts of the test
- ALWAYS check whether the behavior of a new test is already covered by an existing test
- DO NOT run integration test scenarios in loops or share their snapshots with
  `insta::allow_duplicates!`. Write explicit command invocations and snapshots; use separate named
  tests for independent scenarios
- DO NOT repeat integration tests for every quiet level, flag alias, boolean spelling, or unrelated
  option combination. Include a variant only when it exercises behavior specific to the change;
  shared parsing and rendering belong in tests for their owning layer
- PREFER explicit fixture setup and command arguments over local helpers that hide the inputs just
  to reduce repetition. Reuse existing `uv-test` helpers for common setup, file reads, filters, and
  cleanup
- PREFER integration tests, e.g., at `it/...` over unit tests
- PREFER putting integration tests in the relevant existing test module. Keep fixtures focused on
  the behavior under test. Explain a non-obvious regression scenario in a test doc comment
- PREFER running specific tests over running the entire test suite
- PREFER `insta` snapshots following patterns in nearby tests over substring assertions
- PREFER `uv_snapshot!` for command output over manual output parsing, sorting, or reconstructed
  snapshots. Use existing context filters for nondeterminism without hiding the behavior under test
- When making changes for Windows from Unix, use `cargo xwin clippy` to check compilation
- NEVER perform builds with the release profile, unless asked or reproducing performance issues
- AVOID using `panic!`, `unreachable!`, `.unwrap()`, unsafe code, and clippy rule ignores
- PREFER patterns like `if let` to handle fallibility
- PREFER exhaustive `match` expressions without wildcard (`_`) arms over `matches!`, so new enum
  variants require explicit handling
- PREFER `uv_macros::DeserializeUntagged` for untagged enums when each variant accepts a distinct
  Serde input shape (string, boolean, sequence, or map). Serde's `#[serde(untagged)]` buffers the
  input to try variants in declaration order
- ALWAYS write `SAFETY` comments following our usual style when writing `unsafe` code
- PREFER `#[expect()]` over `[allow()]` if clippy must be disabled
- PREFER let chains (`if let` combined with `&&`) over nested `if let` statements
- NEVER update all dependencies in the lockfile and ALWAYS use `cargo update --precise` to make
  lockfile changes
- NEVER assume clippy warnings or test failures are pre-existing, it is very rare that `main` has
  warnings
- ALWAYS use `.github/automations-dispatch.json` to trigger privileged workflows from GitHub webhook
  events instead of adding `pull_request_target` workflows
- NEVER suppress the `dangerous-triggers` security lint; extend the automation dispatcher in a
  separate pull request if it does not support the required event
- PREFER top-level imports over local imports or fully qualified names
- AVOID shortening variable names, e.g., use `version` instead of `ver`, and `requires_python`
  instead of `rp`
- PREFER [`TypeName`] references when writing Rust doc comments
- DO NOT leak our conversation, prompt, or iteration history into code comments, pull request
  descriptions, or other maintainer-facing prose. Write for readers who have not seen our
  conversation.
- ALWAYS reread new or edited code comments in the finished file without the diff. Rewrite or
  remove any that depend on knowing what changed. When a comment names a cause or constraint,
  explain how the code responds. For example, "Git localizes fetch errors, so we set `LC_ALL=C`
  to get the English diagnostics uv matches for missing refs and disallowed transports." Name the
  specific compatibility constraint if one applies. Avoid "preserve the existing behavior".
- Use test comments to explain what the code leaves implicit, such as why an assertion depends
  on a particular setup or an earlier check. Omit comments that merely restate assertions or
  speculate about mistakes in the test itself.
- ALWAYS check if a new or modified test needs a `#[cfg(feature = "test-...")]` gate
