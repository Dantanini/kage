# Keeping a streamed reply intact

[繁體中文](streaming.zh-TW.md) · [Overview](../../README.md)

A reader sees the first paragraph twice. The model wrote it once. The difference appears when the bot edits an answer it has already sent.

## Repeated text after an edit

The streaming sender cuts a reply as text arrives. A control line takes up space in that calculation. At the end of the turn the pipeline consumes the control line, then splits the cleaned text again. The drawings below use A and B for visible paragraphs.

```text
Reader sees               [ A ] [ B ]
Clean text now fits in    [ A B ]
Replace last with whole   [ A ] [ A B ]   wrong
Keep delivered segments   [ A ] [ B ]     expected
```

Counting is insufficient. Two cuts can both yield two messages while moving a few words across the join. Replacing just one message could lose the moved words.

## The decision

The sender already renders mentions when it sends a message. A second edit is optional. [plan_after_stream](../../src/bot/stream.rs) compares the proposed chunks with the end of the list of posted bodies.

- If any segment is unsent, or the number of posted bodies differs from the number of IDs, skip the rewrite and do not resend continuations.
- For a split reply, edit only an exact sequence of trailing bodies paired with their original IDs. Keep the existing split on a mismatch.
- An unsplit answer can still be rewritten as a whole. The splitter also keeps mention placeholders intact across a size boundary.

This favors a stable transcript over late formatting. A missing delivery still needs separate handling. The comparison adds local work and retains segment bodies for the turn. No extra model request is needed. These tests do not measure network latency.

## Progress on the latest message

People watching a long task on a phone can miss a progress update at the top. [Turn status](../../src/bot/turn_status.rs) moves progress to the most recent message. Unavailable action counts are displayed as a dash. The [vendor contract](../../src/bot/vendor.rs) is where to check which events are available. A successful completion should leave one final footer on the last message.

## Reproduce the checks

From the root of a [prepared build](../START.md#install-the-tools) on Linux, run `python3 -I examples/first_run.py demo` once so the locked packages are downloaded. Then run the command below. It starts from an empty environment and compiles offline from the packages that step downloaded. Proxy settings and other variables in your shell stay out of the build and the tests. If your shell sets `CARGO_HOME`, `RUSTUP_HOME` or `RUSTUP_TOOLCHAIN`, add each one after `PATH` in the same `NAME="$NAME"` form.

```sh
env -i HOME="$HOME" PATH="$PATH" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo test --locked --offline -j 1 --message-format=short --lib mention_cleanup_
```

The first fixture uses a 400-character prefix, a 200-character control value, 2,960 more characters and a mention. Two live messages become one cleaned chunk. The second fixture repeats `文🙂` 1,200 times and puts a mention at either end. Both splits produce two chunks.

Inspect `check_mention_rows` in [the turn tests](../../src/bot/turn_status.rs). It compares every visible body with its original, checks both bookends once, renders a single link, removes the earlier progress line and checks one completion footer. The [splitter tests](../../src/bot/stream.rs) exercise boundaries and missing receipts. The transport is a test double. The assertions cover local delivery decisions and rendering only.
