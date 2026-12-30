# Local development

`rust-toolchain.toml` pins the dev toolchain at 1.100. The minimum supported version is 1.98 (`rust-version` in the workspace manifest). `cargo +1.98 check` is the MSRV check. That selector is the toolchain named `1.98`, which is not the same install as `1.98.0`, so both toolchains need to be installed:

```sh
rustup toolchain install 1.100.0 --profile minimal --component rustfmt,clippy,llvm-tools-preview
rustup toolchain install 1.98
```

Install the CI tools with the pinned toolchain. `cargo-shear` 1.14.1 does not build on rustc 1.91, which is what an un-updated `stable` may still be:

```sh
cargo +1.100.0 install --locked cargo-nextest cargo-hack cargo-deny cargo-shear cargo-llvm-cov
```

`actionlint` checks the workflow files; install it with your package manager.

The commands CI runs are listed in `AGENTS.md`. Run that list on a clean tree before pushing. Docker is required only for `cargo nextest run --workspace --profile integration`. The default nextest profile does not run those tests.

The live Apple test account is `~/.config/ibridge/test-account.env`. Do not create a repo `.env`, and do not print the password.

Install BeautifulRust with the pinned command in `AGENTS.md`:

```sh
npx skills add morganlinton/BeautifulRust@b9718436d77ee7bcf17cdcb6aa27628feb95d97a
```

Do not enable its remote MCP server.

## Tests with a paused clock

`#[tokio::test(start_paused = true)]` freezes Tokio's clock. A test moves it with `tokio::time::advance`. The paused clock does not stop real work.

**`tokio::fs` runs on the blocking pool.** Every `tokio::fs` call, and `spawn_blocking`, hands the work to a separate thread. A fixed number of `yield_now().await` calls only lets other tasks run; it does not wait for that thread. On a slow or busy machine, such as GitHub's 2-core Linux runner, the test looks at the disk before the work has finished. The backup schedule tests in `crates/ibridge-hosted/src/backup.rs` failed this way, with `the first copy is taken at once` and `a restart does not take an extra copy`, while they usually passed on a quiet Mac (a cold-build run on a Mac failed too).

What to do:

- Wait for something the code under test does, not for a number of yields. In the backup tests the clock closure counts its reads, and `settle(&reads, n)` waits until the count reaches `n`. The code reads the clock right before it sleeps, so the count says it is waiting again. A test that asserts nothing happened (no extra copy after a restart) waits on the same signal first. Otherwise it passes because the code has not run yet.
- Poll with `yield_now().await` and a short `std::thread::sleep`, and bound the poll by real time (`std::time::Instant`), with a message that says what never happened. Do not poll with `tokio::time::sleep`; under a paused clock it moves the clock the test is checking.

What never to do: raise the yield count, add a retry, loosen an assertion, or add `#[ignore]` to get a green run. They hide the race and it comes back on a slower machine.

Find a flake of this kind by loading the machine and repeating the tests. Twelve busy loops reproduced the failure on a Mac in 6 of 100 runs; the first run after a cold build also failed:

```sh
for i in $(seq 12); do (yes >/dev/null &); done
cargo nextest run -p ibridge-hosted -E 'test(/backup::tests/)' --no-fail-fast --stress-count 300
pkill -x yes
```

Stop the loops with `pkill -x yes` when it ends, or the machine stays loaded. A test counts as fixed when every iteration passes under that load. To match CI more closely, run the tests in a Linux container with two CPUs (`docker run --cpus=2`, behind `lockf -k <repo>/.git/ibridge-docker.lock`).

Traps:

- A quiet machine hides the race. 50 stress iterations with no load all passed. Always add load.
- `--stress-count` runs the whole filtered set each iteration. A failure's name tells which test; do not assume it is the one named in CI. The rotation test failed too.
- A fixed `std::thread::sleep` in a test is also a guess, not a fix. Wait for the signal.

## Use nextest, not cargo test

Run tests with `cargo nextest run`, as CI does. It gives each test its own process. `cargo test` runs a file's tests as threads of one process, and a test that captures log events can then see none, because `tracing` keeps process-wide state about which events anyone listens to. `nothing_typed_or_suggested_reaches_the_log` in `crates/ibridge-server/tests/completions.rs` fails this way with `a failed completion is logged by name, got []`: 96 of 100 runs of that file's tests in one process on 1.2.0, and none when it ran alone or with `--test-threads=1`. That failure says nothing about your change. Check with:

```sh
cargo nextest run -p ibridge-server -E 'test(nothing_typed_or_suggested_reaches_the_log)' --stress-count 100
```

## Temporary files in tests

Never name a temporary path by the time or the process id. Use `tempfile` (`tempfile::tempdir()` or `NamedTempFile`), which creates the path exclusively and removes it on drop. It is a workspace dependency; add `tempfile.workspace = true` to the crate's `[dev-dependencies]` if it is not there.

Why: nextest runs each test in its own process, many at once, and the system clock is coarser than its nanosecond unit suggests (macOS moves in whole microseconds). Two processes can read the same value. `create_dir_all` then succeeds for both, and they share one directory. The store tests in `crates/ibridge-hosted/src/store/mod.rs` named theirs `ibridge-store-<nanos>` and failed this way, with `table accounts already exists`.

Find a collision by repeating the tests:

```sh
cargo nextest run -p ibridge-hosted -E 'test(/store::tests/)' --stress-count 100
```

Traps:

- It looks like a broken migration. The error comes from whichever test lost the race, so the failing test changes between runs. Check how the path is named before reading the schema code.
- One run usually passes. The failure above first showed on iteration 53.
- A counter in a `static` does not help: each test is a separate process.

## IMAP pool: never reuse a session whose stream ended

**Cause.** When async-imap's parser rejects a reply line, it ends that connection's stream for good: `ImapStream` sets `read_closed` and every later read returns `None` (`imap_stream.rs`, `poll_next`). `run_checked` reports this as `Ok(Checked { unparsed: true })`, so a search that hits one unreadable message returns normally with `warnings` set. If the caller then puts the session back in the pool, every later call on that account fails at once. `select` and `status` return default values on an ended stream, not errors, so a search then fails with `Protocol` (no `UIDVALIDITY`) and a mailbox list fails with `Network`. The client sees a bare "internal error" until the connection is dropped, and an agent that polls mail keeps it alive.

**Rules** (`crates/ibridge-mail/src/imap/pool.rs`):

- Every call that leases a session ends with `lease.settle(result)`, never `lease.release()`. `settle` puts the session back only when the stream is good. It drops the lease, which frees the slot without reuse, after `CoreError::Network` or after any command that came back unparsed. `Refused` and `RateLimited` come from a tagged `NO` or `BAD`, so the session stays. `map_command` also maps a `ImapError::Parse` from a direct async-imap call (`select`, `status`) to `Protocol`, which `settle` keeps; only the `NOOP` probe below catches that session. A dead stream seen by such a call is `ImapError::Io`, which maps to `Network`: the `STATUS` loop in `list_with` returns it, so `settle` drops the session (it used to count the folder as empty).
- Run commands with `lease.run(...)`, not `run_checked(session, ...)`. `Lease::run` is what records an unparsed reply on the lease. `lease.release()` stays only for code that has not run a command.
- `ImapPool::reuse` probes an idle session with a `NOOP` read through `run_checked`. Never use `Session::noop()` for this: in async-imap 0.12 `parse_noop` returns `Ok(())` when the stream yields `None` (`parse.rs`), so `noop()` passes on an ended stream. The probe is the backstop for the silent `select` and `status` cases, which `settle` cannot see.
- The `NOOP` probe has `PROBE_LIMIT` (2 s; iCloud answers in about 0.15 s). A connection that died without a word never answers, and an unbounded probe then spends the caller's whole deadline, such as the 8 s a Sent copy has, although a fresh login would have worked. On the limit, `reuse` drops that session and logs in; it does not probe a second idle session, so one checkout loses at most 2 s. Never await a reply on an idle session without a limit.
- Find a mailbox by role with `lease_with_role_path` (`crates/ibridge-mail/src/imap/mailbox.rs`): one `LIST`, on the lease the next command uses. Never use `listed()` or `list_with` for it. They add one `STATUS` round trip per mailbox for counts that say nothing about roles (about 0.12 s each on iCloud), which a call with a deadline, such as the 8 s a Sent copy has, pays for every folder the account has, and one folder's rate limit or dropped connection fails the lookup. Only `mail_list_mailboxes` needs the counts. Guard: `send_appends_to_sent_messages`, `create_draft_appends_with_draft_flag` and `move_to_role_trash` in `session.rs` fail on any `STATUS`; run them with `cargo nextest run -p ibridge-mail -E 'test(/session::tests::(send_appends_to_sent|create_draft_appends|move_to_role_trash)/)'`.
- Never match a parse failure or `THROTTLED` against an error's text. async-imap's `read_response` fails with `io::Error::other` whose text is the parse error and the unread buffer, so `to_string()` copies up to 110 KiB of mail and mail that holds the word `THROTTLED` would read as a rate limit. `is_parse_failure` checks the error kind and that a payload exists; `throttled` reads only the text of a server `NO` or `BAD`.
- Never print or log the parse error's `Display` or `Debug`. async-imap formats it as `"{:?} during parsing of {:?}"` with the whole unread buffer, which is mail content and can be about 110 KiB. Record the command, the UID and the error kind only.

**Tests.** `crates/ibridge-mail/src/imap/pool.rs`, module `tests`:

- `search_after_an_unparsed_reply_logs_in_again`, `get_message_after_an_unparsed_reply_logs_in_again`, `list_mailboxes_after_an_unparsed_reply_logs_in_again` and `a_write_after_an_unparsed_reply_logs_in_again` use `FakeScript { corrupt_fetch_once: true, .. }` (only the first inbox `FETCH` is corrupt, on any connection). `list_mailboxes_with_an_unparsed_list_reply_logs_in_again` does the same for the `LIST` itself with `corrupt_list_once`. They assert a second `LOGIN` and that no `NOOP` came before it, so they fail when `settle` stops discarding even though the `NOOP` probe would catch the dead session later.
- `a_network_failure_in_the_status_loop_drops_the_session` and `a_parse_error_that_holds_the_word_throttled_is_not_rate_limited` use `corrupt_status_once`, and `a_write_whose_own_reply_is_unparsed_ends_the_session` uses `corrupt_write_once`, the same way.
- `settle_discards_the_session_only_after_a_network_failure` is the keep/discard table; `a_clean_refusal_keeps_the_session` covers a tagged `NO`.
- `a_session_whose_stream_ended_is_not_reused` releases a lease directly after an unparsed reply and asserts the probe fails it.
- `a_read_on_a_session_that_went_silent_logs_in_again` and `one_checkout_waits_for_at_most_one_silent_session` cover the probe limit with `FakeScript { stall_first_connection_on: Some("NOOP"), .. }` and `stall_on: Some("NOOP")`, on a paused clock; `send_saves_the_copy_when_the_idle_connection_has_gone_silent` in `session.rs` covers a send. Reproduce with `cargo nextest run -p ibridge-mail -E 'test(/silent/)'`.

Reproduce against the real server with the owner's test account (read-only; prints status, counts and timing only): a scratch crate that depends on `ibridge-mail` by path and runs an unfiltered INBOX search, then a `since` search and an `unread` search. Before the fix the second and third fail in 0.00 s with `Protocol`. Reproduce in the fake with `cargo nextest run -p ibridge-mail -E 'test(/unparsed_reply|unparsed_list_reply|stream_ended|settle_discards/)'`.
