# Running LiveTest in a workspace

For normal service deployment use the [single-account setup script](sessions.md).
The two-account fixture below remains dedicated to integration testing.

Use the compiled OctoGram binary and its bundled TDLib on a Linux worker.
The test imports profiles A and B into the same manager as `alice` and `bob`,
removes the bootstrap key, and starts a single `127.0.0.1:0` listener.
It checks `/healthz`, issues short-lived API tokens through the CLI and calls
both account paths on the shared port. A signed webhook receiver runs in the same
workspace on a private Unix socket. No public port, external test server
or CI-specific login is needed.

## Run the CLI and HTTP tests without Telegram

Run the scripts from a checkout of the same commit as the binary. On
Ubuntu 24.04 or 26.04 amd64, download the matching `octogram-ubuntu24.04-amd64`
or `octogram-ubuntu26.04-amd64` artifact from a successful CI run. Unzip it
into an empty `dist` directory. Keep the bundled `lib/` beside the binary.

```bash
suite="ubuntu$(. /etc/os-release && echo "$VERSION_ID")"
mkdir -p dist/app
(cd dist && sha256sum -c "SHA256SUMS-$suite" &&
    tar -xzf octogram_*_"${suite}"_amd64.tar.gz -C app)
dist/app/octogram doctor
bash tests/cli.sh dist/app/octogram
node tests/applications.mjs dist/app/octogram
bash tests/live-workspace.sh dist/app/octogram
```

`doctor` checks the bundled TDLib. The scripts use the real
binary, CLI, storage and HTTP listeners with a synthetic TDLib.
The Applications suite completes QR and phone sign-in, including QR renewal,
an incorrect code, email and two-step verification. It checks device proof,
scope enforcement, token rotation, stream shutdown and independent revocation.
The last script checks both accounts, rejects invalid targets before writing, and
checks that a missing or wrong key cannot start a live run. CI runs these
checks on every pull request with no Telegram secrets. They need Bash, a C
compiler, jq, curl, PHP with cURL, Node.js 20.11+, util-linux, OpenSSL and GnuPG.

## Prepare the two real test accounts

1. Use two dedicated regular users A and B. Save each other as contacts,
   exchange one direct message each way and allow A to invite B.
2. Have A create a private channel and private supergroup. Add B to both as
   an ordinary subscriber or member. Keep exactly these two users. Allow
   members to post messages and polls. Disable content protection, automatic
   deletion and slow mode. Leave the username, location and linked discussion
   group unset.
3. If the group is a basic group, A can upgrade it in Telegram Desktop
   under **Manage group → Chat history for new members → Visible**. Save
   the change and keep the group private. The upgrade changes its ID.
4. Once B has joined and the supergroup is ready, post a permanent message
   to each chat. Verify B can read both. The test determines the direct chat
   from the two Telegram user IDs.

## One-time setup

Use a trusted terminal with the binary, bundled TDLib, Bash, jq, OpenSSL
and GnuPG. Prepare both chats before starting. Choose a private path
outside the checkout. The script creates the directory itself.

```bash
bash scripts/live-setup.sh dist/app/octogram "$HOME/octogram-live"
```

Sign in as A, then B. For each fresh installation, enter the application
ID and hash from [Telegram](https://my.telegram.org/apps), phone number,
current login code and any required second factor. Stay in the same
terminal. The script runs `chats` after each sign-in. Ignore the CLI
suggestion to start `serve`.

Enter the two negative IDs from the listings, including the minus signs.
Choose the row marked `channel` first and `supergroup` second. A row marked
`group` is a basic group. Setup encrypts both installations and the target
selection with GnuPG and removes the temporary directory on exit.

If setup fails, retry with a new directory or use `rmdir "$HOME/octogram-live"`
to remove an empty one. Preserve any existing package and key.

- `live-test.tar.gpg` is the encrypted test data file. Supply it as a file
  in the workspace.
- `live-test.key` holds the generated key. Supply its value as the masked CI
  secret `OCTOGRAM_LIVE_KEY`. Keep this file outside the repository.

Together these inputs give control of both test accounts. Use only test
accounts, never production profiles. Keep the key separate from the
encrypted file. Never upload decrypted files, logs or keys as artifacts.
Only run reviewed code with the secret. Do not run two jobs against the
same accounts simultaneously.

## Run locally before enabling CI

Install Node.js 20.11+ (22 or later recommended), Bash, GnuPG, GNU tar
and coreutils. Check that `timeout` can launch `node` from the runner's
PATH, then run the suite. Wait for `LiveTest passed` before configuring CI.

```bash
env -i PATH="$PATH" timeout --kill-after=60s 15m node --version &&
OCTOGRAM_LIVE_KEY=$(<"$HOME/octogram-live/live-test.key") \
    bash scripts/live-test.sh dist/app/octogram "$HOME/octogram-live/live-test.tar.gpg"
```

The runner verifies the encrypted input before extracting it into a fresh
private temporary directory. It starts the suite without inheriting the
key or other CI secrets. A run stops on an unconfirmed identity, missing
input or wrong target. On exit the runner removes the working state. Use
a disposable worker or protected temporary filesystem for sensitive data.
An abrupt machine failure can prevent cleanup.

## GitHub Actions

The [CI job](../.github/workflows/ci.yml) downloads and checks the Ubuntu
24.04 archive from the same run, then uses its executable directly.
The encrypted data file can exceed the size of one repository secret.

1. Prefer a private, direct HTTPS download of `live-test.tar.gpg`. Set its
   read-only URL as repository secret `OCTOGRAM_LIVE_FILE_URL`. The URL
   must return the encrypted bytes within 60 seconds in a single GET,
   without a redirect, a sign-in page or a browser session. Check that
   the download matches the local file with `cmp`. Renew expiring URLs
   before a release. If you already supply a file
   in the checkout using GitHub's [large secret pattern](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets#storing-large-secrets),
   omit the URL and place **only ciphertext** at `.github/live-test.tar.gpg`.
   Public Git history is permanent. Never commit the key.
2. Set `OCTOGRAM_LIVE_KEY` under **Settings → Secrets and variables →
   Actions → Repository secrets**. The GitHub CLI can read it from stdin.

   ```bash
   gh secret set OCTOGRAM_LIVE_KEY -R octoleo/octogram < "$HOME/octogram-live/live-test.key"
   ```

3. Choose **Actions → CI → Run workflow** on the reviewed `main` branch
   and enable only **Run LiveTest**. With the GitHub CLI, run

   ```bash
   gh workflow run ci.yml -R octoleo/octogram \
       --ref main -f live_test=true -f publish=false -f crates_io=false
   ```

4. Open **Packaged CLI and API → LiveTest with real Telegram users and
   signed webhooks** and confirm `LiveTest passed`. Routine CI can pass
   with the live step skipped.

The live step runs only on explicit dispatch or a planned release.
A release requires a successful live step before staging. A routine PR
never receives the key. The CLI issues fresh OctoGram grants for each run.
The encrypted test installation stays unchanged. Recreate it and rotate
its key if either user signs out or Telegram revokes authorization.

## Applications coverage

The live run registers a key-restricted application in the disposable workspace
using the existing test app credentials. It checks the public metadata, rejects
an ordinary API bearer, reaches the phone prompt and obtains a real Telegram
QR challenge. It cancels both transactions before any number is sent or QR is
approved. It also checks denial and success of view reporting on a message
created by the test. It never provisions another Telegram user.

Completing a fresh Telegram login requires a human with an existing account.
For a private acceptance check, use a separate [Applications](applications.md)
deployment with one of the same dedicated users outside a CI run. Pair with
a test installation key, approve the QR on that user's device, confirm a
permitted history read and a denied action, then revoke the installation.
Check that only its session disappears in Telegram. Repeat for phone login
with the account owner's cooperation. Never supply live answers to CI.

## What a live pass means

| Exercise | Evidence required |
| --- | --- |
| Authorization | Two different pinned users, independent workers on one listener, ownership checks, narrow grant denials and cross-account denial |
| Recovery | B returns 503 for a signed delivery, restarts with the delivery pending, then receives the same body and delivery ID |
| Delivery | Both an event-only and a full notification plus an account update, HMAC verification, edit and delete notifications |
| Messages | Both users see existing history, independent reads confirm the channel, supergroup and two-way private message lifecycle, group SSE and a poll vote and closure |
| Media and forwarding | Forwarded text is observed by B, uploaded bytes match B's temporary signed download |
| Administration | New group and channel, updated titles and descriptions, invitation and membership verification, denied administration by B and cleanup |

A pass covers these scenarios. It does not certify every TDLib method,
Telegram account entitlement, bot, device, third-party webhook service or
network condition. The CLI catalog reports policy, independently of live
coverage. Never log a Telegram response to diagnose a public CI failure.
Check the failing phase and inspect only the disposable accounts in private.

LiveTest removes its own messages and temporary chats. Telegram can limit
chat creation and invitations. A failed or interrupted run may leave
test content behind. Inspect only the dedicated chats for items starting
with `og-`. To retire the test installation, revoke both OctoGram devices
in Telegram and remove the key and encrypted input from CI.
