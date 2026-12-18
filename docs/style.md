# Code style

celestia-rs follows [TigerStyle](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md),
TigerBeetle's style guide, with changes for two facts about this project:

1. **Go is the specification.** The node must give the same results as
   celestia-app and celestia-core for every input. Where a TigerStyle rule
   would change an observable result (an error code, a gas count, an app
   hash, a refusal), the Go behaviour wins. See `docs/security.md`,
   "Reviewed reports that are not vulnerabilities".
2. **Safety stops are features.** An app-hash mismatch, corrupt signing
   state or a possible double sign stops the node (`docs/quality.md`). Do
   not weaken a stop to follow a style rule.

The order of priorities is the same as TigerStyle's: safety, then
performance, then developer experience.

Each rule below has a status:

- **Enforced**: a tool fails CI when the rule is broken.
- **Adopted**: reviewers apply the rule to new and changed code.
- **Adapted**: the rule applies with the change given here.
- **Not adopted**: the reason is given.

## Ratchets

A rule with many findings in existing code starts as a ratchet.
`scripts/quality/style-baseline.json` allows each file the findings it
had when the rule was enforced, so old code passes and new code follows
the rule. The counts only go down. A file over its count fails CI. After
a fix, run `scripts/quality/style_check.py --update-baseline`, which
lowers the counts and never raises one. A baseline looser than the tree
prints a note but does not fail, because two pull requests that each pass
could otherwise fail together after both merge. Do not raise a count by
hand: fix the new finding instead.

## Safety

### Assertions

**Adopted.** Assertions find programmer errors. An assertion that fails
shows a bug in this node, never a bad input from a peer, a client or the
chain.

- Assert preconditions, postconditions and invariants of functions that
  keep their own state: the signer, the WAL, stores, caches, queues and
  pools.
- **Split compound assertions** (enforced). Write `assert!(a);
  assert!(b);`, not `assert!(a && b);`. The failure then says which
  condition was false. An `||` stays in one assertion.
  `scripts/quality/style_check.py` finds compound assertions; CI runs it
  in the "Quality evidence accounting" step.
- Assert the positive space and the negative space: test that valid
  values pass and that the values next to them fail.
- Assert relations between constants at compile time:
  `const _: () = assert!(BLOCK_PARTS_MAX <= u16::MAX as usize);`.
- Pair assertions across a boundary: assert a property where data is
  written and again where it is read back.

**Adapted for Go conformance.** Do not add an assertion where Go returns an
error or a response, or where the input comes from outside the process.
Return the same error that Go returns. The release profile keeps
`panic = "unwind"` so that a panic on a peer or RPC thread ends only that
thread, as in Go; a panic on the consensus or execution path still stops
the node. Thus an assertion on the execution path is a safety stop: add one
only where continuing could sign or commit wrong state.

TigerStyle asks for an average of two assertions per function. We do not
count assertions, because a count rewards assertions that cannot fail.

### Control flow and limits

- **Adopted: bound every loop and queue.** A loop that reads from the
  network, a peer or a file has a limit: a count, a size in bytes or a
  deadline. Write the limit as a named constant with a unit
  (`MESSAGE_BYTES_MAX`).
- **Enforced: bounded channels.** Channels between tasks and threads have
  a capacity. `clippy.toml` disallows the unbounded constructors
  (`std::sync::mpsc::channel`, `tokio::sync::mpsc::unbounded_channel` and
  the crossbeam, async-channel and futures ones). Where Go gives the
  channel a capacity, use the same value. Decide what a full channel
  does, and say it in a comment: wait (the consumer is another thread
  that always drains), fail at once with an error, or drop an item that
  is sent again later. Never wait on a channel that the waiting thread
  drains itself. A remaining unbounded channel has
  `#[expect(clippy::disallowed_methods, reason = "...")]`, which says why.
- **Adopted: no recursion on external input.** A recursive function that
  walks data from a peer or a transaction (Amino, protobuf `Any`, JSON,
  IAVL proofs) has a depth limit. Where Go has a depth limit, use the same
  value.
- **Adopted: split compound conditions.** Prefer nested `if` or `match`
  arms to long `&&` / `||` chains, so that each branch is visible. State
  conditions positively: `if index < count`, not `if !(index >= count)`.
- **Enforced: handle all errors.** Do not drop a value with `let _ =` or
  `_ =` unless a comment on the line before, or at the end of the line,
  says why it does not matter. `scripts/quality/style_check.py` reports
  the `ignored-result` rule. Existing code is under a ratchet (see
  "Ratchets").

### Types and arithmetic

- **Adapted: sized integers.** Use `u64`, `i64` and the other sized types
  for every value that is part of the protocol or stored on disk. `usize`
  is for lengths and indexes of values in memory only. Convert with
  `try_from`, not `as`, unless the conversion cannot lose data; Clippy's
  `cast_*` lints (enforced, `pedantic`) flag the rest.
- **Enforced: overflow checks.** Release builds keep `overflow-checks =
  true`. Where Go wraps or saturates, use `wrapping_*` or `saturating_*` so
  that the intent is visible.

### Memory

**Not adopted: static allocation at startup.** TigerBeetle allocates all
memory once. A Celestia node holds state whose size the chain sets (the
validator set, the mempool, blocks of up to the consensus parameter
maximum), so allocation at run time stays. Instead, every buffer that a
peer can make larger has a limit (see "Control flow and limits").

### Scope and functions

- **Adopted: smallest scope.** Declare a variable where it is used.
- **Enforced, adapted: function length.** A function has at most 70
  lines, from `fn` to its closing brace, as TigerStyle asks.
  `scripts/quality/style_check.py` reports the `long-function` rule, and
  existing functions are under a ratchet. `docs/quality.md` does not allow
  a universal length limit, because it can split a Go state transition
  into parts that are harder to compare with Go. So a ported function may
  keep the shape of its Go source with
  `#[expect(clippy::too_many_lines, reason = "...")]`, which also exempts
  it from the 70-line rule. Clippy's `too_many_lines` (100 lines) stays.
- **Adopted: push `if`s up and `for`s down.** The parent function decides
  control flow; leaf functions compute.

### Compiler warnings

**Enforced.** CI runs `cargo clippy --workspace --all-targets
--all-features -- -D warnings` with the `all` and `pedantic` groups and
the extra lints in the root `Cargo.toml`.

**Enforced: always say why.** Every lint suppression states its reason
(`clippy::allow_attributes_without_reason`):
`#[expect(clippy::cast_possible_truncation, reason = "a square is at most
512 shares wide")]`. Prefer `#[expect]` to `#[allow]`, so that a
suppression that is no longer needed fails the build. Use `#[allow]` only
where the lint fires in some build configurations and not in others.
Generated code is exempt where it is included.

## Performance

**Adopted.** Do a back-of-the-envelope calculation of network, disk,
memory and CPU before a design, in that order. Record measurements in
`docs/benchmarks/`. Batch work at a boundary (database writes, peer
messages, signature checks) instead of one item at a time.

## Developer experience

### Naming

- **Adopted: no abbreviations** in new names, except for well-known terms
  (`id`, `rpc`, `tx`, `abci`, `nmt`) and short loop indexes.
- **Adopted: units and qualifiers last**, in order of significance:
  `timeout_propose_ms`, `latency_ms_max`, `height_last`. Then related names
  line up: `height_first`, `height_last`.
- **Adapted:** names that mirror a Go or protobuf name (`max_bytes`,
  `MaxGas`, `TimeoutPropose`) keep the Go spelling, so that a reader can
  find the source. Configuration keys and RPC fields never change for
  style.
- **Adopted: index, count and size.** An `index` is 0-based, a `count` is
  `index + 1`, and a `size` is a count multiplied by a unit. Name each
  value for what it is.

### Comments

- **Adopted:** comments are sentences, with a capital letter and a full
  stop. A comment says *why*. Cite the Go source (repository, file and,
  where it helps, the function) for ported behaviour.
- **Enforced:** a test starts with a comment that says what it proves,
  above its attributes or as the first line of its body (rule
  `test-comment`, under a ratchet).
- **Enforced: no technical debt without an owner.** A `TODO`, `FIXME`,
  `XXX` or `HACK` comment names its issue: a URL, `#123` or a Linear ID
  (rule `todo-comment`).

### Layout

- **Enforced:** `rustfmt` with `max_width = 100`.
- **Enforced:** comments also stay within 100 columns.
  `scripts/quality/style_check.py` checks this, because `rustfmt` does not
  wrap comments. It allows Markdown table rows, lines in a code block, and a
  word that cannot fit on any line, such as a URL. It skips generated files.
- **Adopted:** string literals stay within 100 columns where they can be
  split without changing the value. `rustfmt` does not wrap them, so this is
  a review rule.

### Dependencies

**Adapted.** TigerBeetle has no dependencies. celestia-rs uses audited
crates where writing our own would add risk (cryptography, RocksDB,
protobuf, async I/O). `deny.toml` controls licences and advisories. A new
dependency needs a reason in the pull request.
